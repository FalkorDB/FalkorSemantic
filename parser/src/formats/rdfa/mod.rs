//! RDFa Parser
//!
//! Reads the statements in the attributes of an HTML document, as
//! [RDFa Core 1.1](https://www.w3.org/TR/rdfa-core/) and
//! [HTML+RDFa 1.1](https://www.w3.org/TR/html-rdfa/) define.

mod names;
mod tree;
mod xml;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::str::FromStr;

use html5ever::{ns, Attribute, QualName};
use oxsdatatypes::{Date, DateTime, Duration, GYear, GYearMonth, Time};

use self::names::{attribute, initial_term, is_term, Curie, Prefixes};
use self::tree::{Data, Tree};
use super::common::{current_limits, reach_limit, ParseErrorInfo};
use crate::rdf::{BlankNode, BlankNodeScope, Iri, Literal, Object, Subject, Triple};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFA: &str = "http://www.w3.org/ns/rdfa#";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

/// The bytes of all values that a document can produce. Nested elements can repeat a text, and
/// attributes an IRI, so that a short document can have very large statements.
const MAX_OUTPUT: usize = 256 * 1024 * 1024;

/// Read an HTML document with RDFa.
///
/// `base` is the IRI of the document, which `<base href>` can replace. Blank nodes get new labels,
/// so that nodes of two documents stay apart.
pub fn parse_rdfa(html: &str, base: Option<&str>) -> Result<Vec<Triple>, ParseErrorInfo> {
    let tree = Tree::parse(html.trim_start_matches('\u{FEFF}'))?;
    let base = base
        .map(|base| oxiri::Iri::parse(base.to_owned()))
        .transpose()
        .map_err(|error| ParseErrorInfo::new(format!("Invalid base IRI: {error}")))?;
    let base = document_base(&tree, base);
    let mut iri = base.as_ref().map_or("", |base| base.as_str());
    iri = iri.split('#').next().unwrap_or_default();
    let document: Resource = Rc::new(Iri::new_unchecked(iri).into());
    let mut reader = Reader {
        tree: &tree,
        base,
        document: Rc::clone(&document),
        scope: BlankNodeScope::generate(),
        triples: Vec::new(),
        output: 0,
        max_output: current_limits().map_or(MAX_OUTPUT, |limits| limits.term_bytes.min(MAX_OUTPUT)),
    };
    let context = Context {
        parent_subject: Rc::clone(&document),
        parent_object: Rc::clone(&document),
        incomplete: Rc::default(),
        lists: Rc::new(Lists::new(&document)),
        prefixes: Rc::default(),
        vocabulary: None,
        language: None,
    };
    reader.elements(context)?;
    reader.copy_patterns()?;
    Ok(reader.triples)
}

/// The IRI that relative ones refer to: the first `<base href>`, or else the one of the document
fn document_base(tree: &Tree, base: Option<oxiri::Iri<String>>) -> Option<oxiri::Iri<String>> {
    let mut open = vec![0];
    while let Some(node) = open.pop() {
        let node = &tree.0[node];
        if let Data::Element { name, attributes } = &node.data {
            if let ("base", Some(href)) = (html_name(name), attribute(attributes, "href")) {
                let href = oxiri::IriRef::parse(href.trim()).ok();
                let href = href.and_then(|href| match &base {
                    Some(base) => base.resolve(&href).ok(),
                    None => oxiri::Iri::parse(href.as_str().to_owned()).ok(),
                });
                return href.or(base);
            }
        }
        open.extend(node.children.iter().rev());
    }
    base
}

/// The name of an HTML element. Those of SVG and MathML have no meaning here.
fn html_name(name: &QualName) -> &str {
    if name.ns == ns!(html) {
        &name.local
    } else {
        ""
    }
}

/// An IRI or a blank node. The empty IRI stands for a relative one in a document without a base.
type Resource = Rc<Subject>;

#[derive(Clone)]
enum Value {
    Resource(Resource),
    Literal(Rc<Literal>),
}

type List = Rc<RefCell<Vec<Value>>>;

/// The lists that `inlist` fills for one subject, by predicate
struct Lists {
    subject: Resource,
    lists: RefCell<BTreeMap<Rc<str>, List>>,
}

impl Lists {
    fn new(subject: &Resource) -> Self {
        Self {
            subject: Rc::clone(subject),
            lists: RefCell::default(),
        }
    }

    fn get(&self, predicate: &Rc<str>) -> List {
        let mut lists = self.lists.borrow_mut();
        Rc::clone(lists.entry(Rc::clone(predicate)).or_default())
    }
}

/// A statement that waits for its other end in an element further inside
enum Incomplete {
    Forward(Rc<str>),
    Reverse(Rc<str>),
    List(List),
}

/// What an element passes to those inside, called "evaluation context" in RDFa
#[derive(Clone)]
struct Context {
    parent_subject: Resource,
    parent_object: Resource,
    incomplete: Rc<Vec<Incomplete>>,
    /// Always the lists of `parent_object`
    lists: Rc<Lists>,
    prefixes: Rc<Prefixes>,
    /// Empty for a relative IRI in a document without a base
    vocabulary: Option<Rc<str>>,
    language: Option<Rc<str>>,
}

/// The context for the elements inside another one, and the lists to write when that one ends
type Inside = (Context, Vec<Rc<Lists>>);

struct Reader<'a> {
    tree: &'a Tree,
    base: Option<oxiri::Iri<String>>,
    document: Resource,
    scope: BlankNodeScope,
    triples: Vec<Triple>,
    output: usize,
    max_output: usize,
}

impl Reader<'_> {
    /// Process all elements in the order of the document. Those that are open are kept here, because
    /// deep nesting would need much stack.
    fn elements(&mut self, context: Context) -> Result<(), ParseErrorInfo> {
        let tree = self.tree;
        let lists = vec![Rc::clone(&context.lists)];
        let mut open = vec![(tree.0[0].children.iter(), context, lists)];
        loop {
            let is_document = open.len() == 1;
            let Some((children, context, lists)) = open.last_mut() else {
                return Ok(());
            };
            if let Some(child) = children.next() {
                if let Some((context, lists)) = self.element(*child, context, is_document)? {
                    open.push((tree.0[*child].children.iter(), context, lists));
                }
            } else {
                // 14
                lists.iter().try_for_each(|lists| self.add_lists(lists))?;
                open.pop();
            }
        }
    }

    /// Process an element. Returns the context for those inside it, and the lists to write when it
    /// ends. The numbers are those of the steps in
    /// <https://www.w3.org/TR/rdfa-core/#s_sequence>.
    fn element(
        &mut self,
        node: usize,
        context: &Context,
        is_root: bool,
    ) -> Result<Option<Inside>, ParseErrorInfo> {
        let tree = self.tree;
        let Data::Element { name, attributes } = &tree.0[node].data else {
            return Ok(None);
        };
        let get = |name: &str| attribute(attributes, name);
        // The parser for HTML can repeat an element with its attributes any number of times.
        self.spend(attributes.iter().map(|a| a.value.len()).sum())?;
        self.spend(names::declaration_cost(attributes))?;
        let mut context = context.clone();

        // 2 to 4
        if let Some(vocabulary) = get("vocab").map(str::trim) {
            context.vocabulary = None;
            if !vocabulary.is_empty() {
                if let Some(iri) = self.iri(vocabulary)? {
                    if let Subject::Iri(iri) = &*iri {
                        context.vocabulary = Some(iri.as_str().into());
                    }
                    // The statement says nothing about a document without a name.
                    if self.base.is_some() {
                        let document = Rc::clone(&self.document);
                        let predicate = format!("{RDFA}usesVocabulary");
                        self.add(&document, &predicate, &Value::Resource(iri))?;
                    }
                }
            }
        }
        context.prefixes = context.prefixes.with(attributes);
        let mut names = attributes.iter();
        let xml_lang = names.find(|attribute| {
            let (space, local) = (&*attribute.name.ns, &*attribute.name.local);
            space.is_empty() && local == "xml:lang" || !space.is_empty() && local == "lang"
        });
        if let Some(language) = xml_lang.map(|a| &*a.value).or_else(|| get("lang")) {
            // One that is not valid counts as absent.
            let language = language.trim();
            context.language = names::is_language(language).then(|| language.into());
        }

        let about = self.reference(get("about"), &context)?;
        let mut target = self.reference(get("resource"), &context)?;
        for name in ["href", "src"] {
            if let (None, Some(value)) = (&target, get(name)) {
                target = self.iri(value.trim())?;
            }
        }
        let property = get("property");
        let types = get("typeof");
        let (mut rel, mut rev) = (get("rel"), get("rev"));
        if property.is_some() {
            // Terms are usual in links that have no meaning in RDFa.
            let has_iri = |value: &&str| value.split_ascii_whitespace().any(|v| v.contains(':'));
            (rel, rev) = (rel.filter(has_iri), rev.filter(has_iri));
        }
        let keep_terms = property.is_none();
        let has_link = rel.or(rev).is_some();
        let is_literal = get("content").is_some() || get("datatype").is_some();

        let root = is_root.then(|| Rc::clone(&self.document));
        // The document has priority over other resources than `about`, but these have it here.
        let section = target.is_none() && matches!(html_name(name), "head" | "body");
        let section = section.then(|| Rc::clone(&context.parent_object));
        let implied = root.or(section);
        let parent = Rc::clone(&context.parent_object);
        let mut skip = false;
        let mut object = None;
        let mut typed = None;
        let subject;
        if !has_link {
            // 5
            if property.is_some() && !is_literal {
                let own = about.clone().or(implied);
                if types.is_some() {
                    typed = own.clone().or(target.clone()).or_else(|| Some(blank()));
                    object.clone_from(&typed);
                }
                subject = own.unwrap_or(parent);
            } else {
                let own = about.clone().or(target.clone()).or(implied);
                let own = own.or_else(|| types.map(|_| blank()));
                skip = own.is_none() && property.is_none();
                subject = own.unwrap_or(parent);
                typed = types.map(|_| Rc::clone(&subject));
            }
        } else {
            // 6
            subject = about.clone().or(implied).unwrap_or(parent);
            object.clone_from(&target);
            if types.is_some() {
                // The root element counts as one with an empty `about`.
                if about.is_some() || is_root {
                    typed = Some(Rc::clone(&subject));
                } else {
                    object = object.or_else(|| Some(blank()));
                    typed.clone_from(&object);
                }
            }
        }

        // 7
        if let (Some(typed), Some(types)) = (&typed, types) {
            for class in self.predicates(types, &context, true)? {
                let class = Rc::new(Iri::new_unchecked(&*class).into());
                self.add(typed, &format!("{RDF}type"), &Value::Resource(class))?;
            }
        }

        // 8. The lists are written when the element ends that has them.
        let mut own_lists = Vec::new();
        let mut lists = Rc::clone(&context.lists);
        if subject != lists.subject {
            lists = Rc::new(Lists::new(&subject));
            own_lists.push(Rc::clone(&lists));
        }

        // 9 and 10
        let rel = self.predicates(rel.unwrap_or_default(), &context, keep_terms)?;
        let rev = self.predicates(rev.unwrap_or_default(), &context, keep_terms)?;
        let in_list = get("inlist").is_some();
        let mut incomplete = Vec::new();
        if let Some(object) = &object {
            let value = Value::Resource(Rc::clone(object));
            for predicate in &rel {
                if in_list {
                    self.push(&lists.get(predicate), &value)?;
                } else {
                    self.add(&subject, predicate, &value)?;
                }
            }
            for predicate in &rev {
                self.add(object, predicate, &Value::Resource(Rc::clone(&subject)))?;
            }
        } else if !rel.is_empty() || !rev.is_empty() {
            incomplete.extend(rel.into_iter().map(|predicate| {
                if in_list {
                    Incomplete::List(lists.get(&predicate))
                } else {
                    Incomplete::Forward(predicate)
                }
            }));
            incomplete.extend(rev.into_iter().map(Incomplete::Reverse));
            object = Some(blank());
        }

        // 11
        let predicates = self.predicates(property.unwrap_or_default(), &context, true)?;
        if !predicates.is_empty() {
            let resource = target.filter(|_| !has_link);
            let resource = resource.or_else(|| typed.filter(|_| get("about").is_none()));
            let is_time = html_name(name) == "time";
            let value = self.value(node, attributes, is_time, resource, &context)?;
            for predicate in &predicates {
                if in_list {
                    self.push(&lists.get(predicate), &value)?;
                } else {
                    self.add(&subject, predicate, &value)?;
                }
            }
        }

        // 12
        if !skip {
            let value = Value::Resource(Rc::clone(&subject));
            for incomplete in &*context.incomplete {
                match incomplete {
                    Incomplete::Forward(predicate) => {
                        self.add(&context.parent_subject, predicate, &value)?;
                    }
                    Incomplete::Reverse(predicate) => {
                        let parent = Value::Resource(Rc::clone(&context.parent_subject));
                        self.add(&subject, predicate, &parent)?;
                    }
                    Incomplete::List(list) => self.push(list, &value)?,
                }
            }

            // 13
            context.parent_object = object.unwrap_or_else(|| Rc::clone(&subject));
            context.parent_subject = subject;
            context.incomplete = Rc::new(incomplete);
            if context.parent_object != lists.subject {
                lists = Rc::new(Lists::new(&context.parent_object));
                own_lists.push(Rc::clone(&lists));
            }
            context.lists = lists;
        }
        Ok(Some((context, own_lists)))
    }

    fn push(&mut self, list: &List, value: &Value) -> Result<(), ParseErrorInfo> {
        self.spend(size_of::<Value>())?;
        list.borrow_mut().push(value.clone());
        Ok(())
    }

    /// The value of `property`
    fn value(
        &mut self,
        node: usize,
        attributes: &[Attribute],
        is_time: bool,
        resource: Option<Resource>,
        context: &Context,
    ) -> Result<Value, ParseErrorInfo> {
        let get = |name: &str| attribute(attributes, name);
        let datatype = match get("datatype") {
            Some(datatype) => self.predicates(datatype, context, true)?.into_iter().next(),
            None => None,
        };
        let datatype = datatype
            .as_deref()
            .filter(|iri| *iri != format!("{RDF}langString"));
        let markup = match datatype.and_then(|iri| iri.strip_prefix(RDF)) {
            Some("XMLLiteral") => {
                let max_size = self.max_output - self.output;
                let xml = xml::content(self.tree, node, &context.prefixes, max_size);
                let (xml, work) = xml.ok_or_else(|| too_large(self.max_output))?;
                self.spend(work)?;
                Some(xml)
            }
            Some("HTML") => {
                let max_size = self.max_output - self.output;
                Some(
                    self.tree
                        .html(node, max_size)
                        .ok_or_else(|| too_large(self.max_output))?,
                )
            }
            _ => None,
        };
        let text = |reader: &mut Self| match get("content").or_else(|| get("datetime")) {
            Some(text) => Ok(text.to_owned()),
            None => {
                // Many elements around the same nodes take time even if there is no text.
                let text = reader.tree.text(node, reader.max_output - reader.output);
                let (text, nodes) = text.ok_or_else(|| too_large(reader.max_output))?;
                reader.spend(nodes.saturating_mul(16)).map(|()| text)
            }
        };
        let literal = if let Some(datatype) = datatype {
            let text = markup.map_or_else(|| text(self), Ok)?;
            Literal::with_datatype(text, Iri::new_unchecked(datatype))
        } else {
            let is_plain = get("datatype").or_else(|| get("content")).is_some();
            let is_time = !is_plain && (is_time || get("datetime").is_some());
            if let (false, false, Some(resource)) = (is_plain, is_time, resource) {
                return Ok(Value::Resource(resource));
            }
            let text = text(self)?;
            match time_datatype(&text).filter(|_| is_time) {
                Some(datatype) => {
                    Literal::with_datatype(text, Iri::new_unchecked(format!("{XSD}{datatype}")))
                }
                None => match &context.language {
                    Some(language) => Literal::with_language(text.as_str(), &**language)
                        .unwrap_or_else(|_| Literal::new(text)),
                    None => Literal::new(text),
                },
            }
        };
        self.spend(literal_size(&literal))?;
        Ok(Value::Literal(Rc::new(literal)))
    }

    /// Count the size of a value, before many of them use up the memory.
    fn spend(&mut self, bytes: usize) -> Result<(), ParseErrorInfo> {
        self.output = self.output.saturating_add(bytes);
        if self.output > self.max_output {
            return Err(too_large(self.max_output));
        }
        Ok(())
    }

    /// Read an IRI, which can be relative. One that is not valid counts as absent.
    fn iri(&mut self, value: &str) -> Result<Option<Resource>, ParseErrorInfo> {
        self.spend(value.len())?;
        let Ok(iri) = oxiri::IriRef::parse(value) else {
            return Ok(None);
        };
        let iri = match &self.base {
            Some(base) => {
                let size = base.as_str().len();
                let iri = base.resolve(&iri);
                self.spend(size)?;
                match iri {
                    Ok(iri) => iri.into_inner(),
                    Err(_) => return Ok(None),
                }
            }
            None if iri.is_absolute() => value.to_owned(),
            None => String::new(),
        };
        Ok(Some(Rc::new(Iri::new_unchecked(iri).into())))
    }

    /// Read `about` or `resource`, with an IRI or a compact IRI.
    fn reference(
        &mut self,
        value: Option<&str>,
        context: &Context,
    ) -> Result<Option<Resource>, ParseErrorInfo> {
        let Some(value) = value.map(str::trim) else {
            return Ok(None);
        };
        self.spend(context.prefixes.lookup_cost(value))?;
        let safe = value.strip_prefix('[').and_then(|v| v.strip_suffix(']'));
        match Curie::read(safe.unwrap_or(value), &context.prefixes) {
            Some(Curie::Iri(iri)) => self.iri(&iri),
            Some(Curie::Blank(label)) => {
                self.spend(label.len() * names::LABEL_GROWTH)?;
                let label = names::blank_label(label);
                Ok(Some(Rc::new(self.scope.map(&label).into())))
            }
            None if safe.is_some() => Ok(None),
            None => self.iri(value),
        }
    }

    /// Read a list of terms, compact IRIs and absolute IRIs. Others are ignored.
    fn predicates(
        &mut self,
        values: &str,
        context: &Context,
        keep_terms: bool,
    ) -> Result<Vec<Rc<str>>, ParseErrorInfo> {
        let mut iris = Vec::new();
        for value in values.split_ascii_whitespace() {
            let iri = if is_term(value) {
                match &context.vocabulary {
                    _ if !keep_terms => None,
                    Some(vocabulary) if vocabulary.is_empty() => return Err(no_base()),
                    Some(vocabulary) => Some(format!("{vocabulary}{value}")),
                    None => initial_term(value).map(str::to_owned),
                }
            } else {
                self.spend(context.prefixes.lookup_cost(value))?;
                match Curie::read(value, &context.prefixes) {
                    // The IRI of a prefix can be relative.
                    Some(Curie::Iri(iri)) if oxiri::Iri::parse(iri.as_str()).is_err() => match self
                        .iri(&iri)?
                        .as_deref()
                    {
                        Some(Subject::Iri(iri)) if iri.as_str().is_empty() => return Err(no_base()),
                        Some(Subject::Iri(iri)) => Some(iri.as_str().to_owned()),
                        _ => None,
                    },
                    Some(Curie::Iri(iri)) => Some(iri),
                    Some(Curie::Blank(_)) => None,
                    None => Some(value.to_owned()),
                }
            };
            if let Some(iri) = iri {
                self.spend(size_of::<Triple>() + iri.len())?;
                if oxiri::Iri::parse(iri.as_str()).is_ok() {
                    iris.push(iri.into());
                }
            }
        }
        Ok(iris)
    }

    fn add(
        &mut self,
        subject: &Resource,
        predicate: &str,
        object: &Value,
    ) -> Result<(), ParseErrorInfo> {
        let has_no_base =
            |resource: &Subject| matches!(resource, Subject::Iri(iri) if iri.as_str().is_empty());
        let object_size = match object {
            Value::Resource(resource) if has_no_base(resource) => return Err(no_base()),
            Value::Resource(resource) => subject_size(resource),
            Value::Literal(literal) => literal_size(literal),
        };
        if has_no_base(subject) {
            return Err(no_base());
        }
        // Before the texts are copied
        self.spend(size_of::<Triple>() + subject_size(subject) + predicate.len() + object_size)?;
        self.triples.push(Triple {
            subject: (**subject).clone(),
            predicate: Iri::new_unchecked(predicate),
            object: match object {
                Value::Resource(resource) => to_object(resource),
                Value::Literal(literal) => (**literal).clone().into(),
            },
        });
        Ok(())
    }

    fn add_lists(&mut self, lists: &Lists) -> Result<(), ParseErrorInfo> {
        let nil: Resource = Rc::new(Iri::new_unchecked(format!("{RDF}nil")).into());
        for (predicate, list) in &*lists.lists.borrow() {
            let mut rest = Rc::clone(&nil);
            for value in list.borrow().iter().rev() {
                let node = blank();
                self.add(&node, &format!("{RDF}first"), value)?;
                self.add(&node, &format!("{RDF}rest"), &Value::Resource(rest))?;
                rest = node;
            }
            self.add(&lists.subject, predicate, &Value::Resource(rest))?;
        }
        Ok(())
    }

    /// Give the properties of each `rdfa:Pattern` to the resources with a `rdfa:copy` of it:
    /// <https://www.w3.org/TR/html-rdfa/#implementing-property-copying>
    fn copy_patterns(&mut self) -> Result<(), ParseErrorInfo> {
        let (copy, pattern) = (format!("{RDFA}copy"), format!("{RDFA}Pattern"));
        let is_pattern_type = |triple: &Triple| {
            triple.predicate.as_str().strip_prefix(RDF) == Some("type")
                && matches!(&triple.object, Object::Iri(iri) if iri.as_str() == pattern)
        };
        let triples = std::mem::take(&mut self.triples);
        let patterns = triples.iter().filter(|triple| is_pattern_type(triple));
        let mut patterns: HashSet<_> = patterns.map(|triple| triple.subject.clone()).collect();
        if patterns.is_empty() {
            self.triples = triples;
            return Ok(());
        }
        // What copies a pattern gets its type too, and so becomes a pattern.
        let mut copying: HashMap<Subject, Vec<&Subject>> = HashMap::new();
        for triple in triples.iter().filter(|t| t.predicate.as_str() == copy) {
            if let Some(target) = to_subject(&triple.object) {
                copying.entry(target).or_default().push(&triple.subject);
            }
        }
        let mut open: Vec<_> = patterns.iter().cloned().collect();
        while let Some(pattern) = open.pop() {
            for subject in copying.remove(&pattern).unwrap_or_default() {
                if patterns.insert(subject.clone()) {
                    open.push(subject.clone());
                }
            }
        }
        // The pattern that a statement copies
        let copied = |triple: &Triple| {
            if triple.predicate.as_str() != copy {
                return None;
            }
            to_subject(&triple.object).filter(|target| patterns.contains(target))
        };
        let mut used: HashMap<Subject, Vec<&Triple>> = HashMap::new();
        let mut copies: HashMap<&Subject, Vec<Subject>> = HashMap::new();
        for triple in &triples {
            if let Some(target) = copied(triple) {
                used.entry(target.clone()).or_default();
                copies.entry(&triple.subject).or_default().push(target);
            }
        }
        if used.is_empty() {
            self.triples = triples;
            return Ok(());
        }
        for triple in &triples {
            if let Some(content) = used.get_mut(&triple.subject) {
                content.push(triple);
            }
        }
        let is_plain = |triple: &Triple| copied(triple).is_none() && !is_pattern_type(triple);
        for (subject, targets) in &copies {
            if used.contains_key(subject) {
                continue;
            }
            let mut seen = HashSet::new();
            let mut open: Vec<_> = targets.iter().collect();
            while let Some(target) = open.pop() {
                self.spend(size_of::<Triple>() + subject_size(target))?;
                if !seen.insert(target) {
                    continue;
                }
                open.extend(copies.get(target).into_iter().flatten());
                for triple in used[target].iter().filter(|triple| is_plain(triple)) {
                    let object_size = triple.object.text_len();
                    let size = subject_size(subject) + triple.predicate.as_str().len();
                    self.spend(size_of::<Triple>() + size + object_size)?;
                    self.triples.push(Triple {
                        subject: (*subject).clone(),
                        ..(*triple).clone()
                    });
                }
            }
        }
        let is_left = triples.iter().map(|triple| {
            !used.contains_key(&triple.subject)
                && (!copies.contains_key(&triple.subject) || is_plain(triple))
        });
        let is_left: Vec<_> = is_left.collect();
        let left = triples.into_iter().zip(is_left);
        self.triples
            .extend(left.filter_map(|(triple, is_left)| is_left.then_some(triple)));
        Ok(())
    }
}

fn too_large(max_output: usize) -> ParseErrorInfo {
    reach_limit();
    ParseErrorInfo::new(format!(
        "The statements of the document need more than {} MiB",
        max_output / (1024 * 1024)
    ))
}

fn no_base() -> ParseErrorInfo {
    ParseErrorInfo::new(
        "The document uses its own address or a relative IRI, and has no base IRI. \
         Set it with the BASE option or <base href>",
    )
}

fn subject_size(resource: &Subject) -> usize {
    match resource {
        Subject::Iri(iri) => iri.as_str().len(),
        Subject::BlankNode(node) => node.label().len(),
    }
}

fn literal_size(literal: &Literal) -> usize {
    let language = literal.language().map_or(0, str::len);
    literal.value().len() + literal.datatype().as_str().len() + language
}

fn to_subject(object: &Object) -> Option<Subject> {
    match object {
        Object::Iri(iri) => Some(iri.clone().into()),
        Object::BlankNode(node) => Some(node.clone().into()),
        Object::Literal(_) | Object::Triple(_) => None,
    }
}

fn to_object(resource: &Subject) -> Object {
    match resource {
        Subject::Iri(iri) => iri.clone().into(),
        Subject::BlankNode(node) => node.clone().into(),
    }
}

fn blank() -> Resource {
    Rc::new(BlankNode::generate().into())
}

/// The datatype of a date or time, if it is one
fn time_datatype(text: &str) -> Option<&'static str> {
    fn is<T: FromStr>(text: &str, datatype: &'static str) -> Option<&'static str> {
        text.parse::<T>().is_ok().then_some(datatype)
    }
    is::<Duration>(text, "duration")
        .or_else(|| is::<DateTime>(text, "dateTime"))
        .or_else(|| is::<Date>(text, "date"))
        .or_else(|| is::<Time>(text, "time"))
        .or_else(|| is::<GYearMonth>(text, "gYearMonth"))
        .or_else(|| is::<GYear>(text, "gYear"))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    const BASE: &str = "http://e.org/dir/page#part";

    fn error(html: &str) -> String {
        parse_rdfa(html, Some(BASE)).unwrap_err().to_string()
    }

    /// The statements in N-Triples, with `[]` for blank nodes
    fn read(html: &str) -> Vec<String> {
        let triples = parse_rdfa(html, Some(BASE)).unwrap();
        let blank = |text: String| {
            if text.starts_with("_:") {
                "[]".to_owned()
            } else {
                text.replace("<http://purl.org/dc/terms/", "<dc:")
            }
        };
        let mut lines: Vec<_> = triples
            .iter()
            .map(|t| {
                let object = blank(t.object.to_string());
                format!(
                    "{} {} {object}",
                    blank(t.subject.to_string()),
                    blank(t.predicate.to_string())
                )
            })
            .collect();
        lines.sort();
        lines
    }

    /// The value of `property` in a paragraph with these attributes and this content
    fn value(attributes: &str, content: &str) -> Literal {
        let html = format!("<div property='dc:title' {attributes}>{content}</div>");
        let triples = parse_rdfa(&html, Some(BASE)).unwrap();
        match &triples[0].object {
            Object::Literal(literal) => literal.clone(),
            other => panic!("{other}"),
        }
    }

    #[test]
    fn test_relative_iris_need_a_base() {
        let html = "<p about='../x' property='dc:title'>A</p>";
        assert_eq!(read(html), ["<http://e.org/x> <dc:title> \"A\""]);
        assert_eq!(
            read("<p property='dc:title'>A</p>"),
            ["<http://e.org/dir/page> <dc:title> \"A\""]
        );
        let with_base = "<base href='http://b.org/a/'><base href='http://c.org/'>";
        let triples = parse_rdfa(&format!("{with_base}{html}"), None).unwrap();
        assert_eq!(triples[0].subject.to_string(), "<http://b.org/x>");
        assert_eq!(
            read(&format!("<base href='/other/'>{html}")),
            ["<http://e.org/x> <dc:title> \"A\""]
        );

        assert!(parse_rdfa(html, None)
            .unwrap_err()
            .to_string()
            .contains("BASE"));
        assert!(parse_rdfa(html, Some("page")).is_err());
        // A term of a vocabulary with an unknown address is not left out in silence.
        let html = "<p about='http://a' vocab='/v#'><i property=p>x</i>";
        assert!(parse_rdfa(html, None).is_err());
        assert_eq!(read(html).len(), 2);
        // This page does not say anything about itself.
        let html = "<p vocab='http://v.org/' typeof=T><a href='/'>x</a><i property=p>y</i></p>";
        assert_eq!(parse_rdfa(html, None).unwrap().len(), 2);
    }

    #[test]
    fn test_prefixes_can_be_relative() {
        let html = "<p prefix='v: /vocab# d: types/' about='#a' typeof='v:T' property='v:name' \
            content=x datatype='d:t'></p>";
        assert_eq!(
            read(html),
            [
                "<http://e.org/dir/page#a> <http://e.org/vocab#name> \
                 \"x\"^^<http://e.org/dir/types/t>"
                    .to_owned(),
                format!("<http://e.org/dir/page#a> <{RDF}type> <http://e.org/vocab#T>"),
            ]
        );
        let html = "<p prefix='v: /vocab#' about='http://a' property='v:name'>x</p>";
        assert!(parse_rdfa(html, None).is_err());
    }

    #[test]
    fn test_marks_in_texts_stay() {
        // Wherever a part of the document starts
        for size in 0..1_100 {
            let text = format!("{}\u{FEFF}z", "x".repeat(size));
            assert_eq!(value("", &text).value(), text);
        }
    }

    #[test]
    fn test_html_in_mathml() {
        let html = "<math about='urn:s'><annotation-xml encoding='text/html'>\
                    <span property='dc:t'>x</span></annotation-xml></math>";
        assert_eq!(read(html), ["<urn:s> <dc:t> \"x\""]);
    }

    #[test]
    fn test_names_in_svg() {
        // Only the HTML element sets the base IRI.
        assert_eq!(
            read("<svg><base href='http://w.org/'/></svg><p about='/x' property='dc:a'>y</p>"),
            ["<http://e.org/x> <dc:a> \"y\""]
        );
        assert_eq!(
            read("<svg xmlns:xlink='http://x.org/' property='xlink:t' content='y'></svg>"),
            ["<http://e.org/dir/page> <http://x.org/t> \"y\""]
        );
        assert_eq!(
            read("<math><time property='dc:a' content='x'>2020</time></math>"),
            ["<http://e.org/dir/page> <dc:a> \"x\""]
        );
    }

    #[test]
    fn test_languages() {
        for (attributes, expected) in [
            ("lang='de'", Some("de")),
            ("lang='de' xml:lang='fr'", Some("fr")),
            ("lang='de' xml:lang=''", None),
            ("lang='not a language'", None),
            ("lang='de' datatype=''", Some("de")),
            ("lang='de' datatype='rdf:langString'", Some("de")),
            ("lang='de' datatype='xsd:string'", None),
        ] {
            assert_eq!(value(attributes, "x").language(), expected, "{attributes}");
        }
    }

    #[test]
    fn test_markup_literals() {
        let xml = |attributes: &str, content: &str| {
            let literal = value(&format!("datatype='rdf:XMLLiteral' {attributes}"), content);
            assert_eq!(literal.datatype().as_str(), format!("{RDF}XMLLiteral"));
            literal.value().to_owned()
        };
        let xhtml = "xmlns=\"http://www.w3.org/1999/xhtml\"";
        assert_eq!(
            xml(
                "",
                "a&amp;b<BR><b title='\"&lt;' class=c>&lt;&gt;</b><!-- x--y -->"
            ),
            format!(
                "a&amp;b<br {xhtml}></br><b {xhtml} class=\"c\" title=\"&quot;&lt;\">\
                 &lt;&gt;</b><!-- x- -y -->"
            )
        );
        // Each outer element has all declarations, and others have their own ones.
        assert_eq!(
            xml("prefix='F: urn:f'", "<i><f:x f:y=1 g:z=2></f:x></i>"),
            format!("<i {xhtml} xmlns:f=\"urn:f\"><f:x gU00003Az=\"2\" f:y=\"1\"></f:x></i>")
        );
        assert_eq!(
            xml(
                "prefix='f: urn:f g: urn:g xml: urn:x 1: urn:1'",
                "<i>f:x</i><b xmlns:g='urn:h'><u prefix='h: urn:h'></u></b>"
            ),
            format!(
                "<i {xhtml} xmlns:f=\"urn:f\" xmlns:g=\"urn:g\">f:x</i>\
                 <b {xhtml} xmlns:f=\"urn:f\" xmlns:g=\"urn:h\">\
                 <u xmlns:h=\"urn:h\" prefix=\"h: urn:h\"></u></b>"
            )
        );
        assert_eq!(
            xml("", "<template><i>x</i></template>"),
            format!("<template {xhtml}><i>x</i></template>")
        );
        assert_eq!(
            xml("", "<svg><a xlink:href='#x' xml:lang=de /></svg>"),
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><a \
             xmlns:xlink=\"http://www.w3.org/1999/xlink\" xlink:href=\"#x\" xml:lang=\"de\">\
             </a></svg>"
        );
        // Names that HTML allows and XML does not
        assert_eq!(
            xml("", "<i a'b=1 1=2>\u{1}</i>"),
            format!("<i {xhtml} U000031=\"2\" aU000027b=\"1\">\u{FFFD}</i>")
        );

        let html = value("datatype='rdf:HTML'", "a<BR><p title=x>&lt;b&gt;<!--c-->");
        assert_eq!(html.value(), "a<br><p title=\"x\">&lt;b&gt;<!--c--></p>");
        assert_eq!(html.datatype().as_str(), format!("{RDF}HTML"));
        let html = "<style property='dc:t' datatype='rdf:HTML'>a < b</style>\
            <i property='dc:t' datatype='rdf:HTML'>a < b</i>";
        let expected =
            |text: &str| format!("<http://e.org/dir/page> <dc:t> \"{text}\"^^<{RDF}HTML>");
        assert_eq!(read(html), [expected("a &lt; b"), expected("a < b")]);
        for html in [
            "<b title=\"&quot;&amp;&lt;&gt;'\">&nbsp;\"'é</b><img src=\"x\"><hr>",
            "<script>a && b</script><noscript>a &amp; b</noscript>",
            "<svg xml:lang=\"en\" xmlns:xlink=\"http://www.w3.org/1999/xlink\">\
             <style>a &gt; b</style><a xlink:href=\"#\"></a></svg>",
        ] {
            assert_eq!(value("datatype='rdf:HTML'", html).value(), html);
        }
        let template = "<template><p>x</p><template>y</template></template>";
        assert_eq!(value("datatype='rdf:HTML'", template).value(), template);
        assert_eq!(value("", &format!("{template}z")).value(), "z");
    }

    #[test]
    fn test_xml_literals_are_well_formed() {
        for content in [
            "<a:b xmlns:a='' a:c=1></a:b>",
            "<x:b x:c=1 y:c=2 xmlns:x=urn:u xmlns:y=urn:u></x:b>",
            "<xmlns:a xmlns:xmlns=urn:a xml:id=x></xmlns:a>",
            "<a: :b=1></a:><a:b:c>",
            "<svg xmlns:xlink='urn:other'><g xlink:href=a xlink:x=b></g></svg>",
            "<math><mi definitionurl=x></mi></math><!----><!---><!-- - --><!--a--->",
            "<p xmlns='urn:x' xml:lang=de>&#1;&#xFFFE;\u{B}\r</p>",
            "<b 'a' \"=\u{300} ` \u{300}x>",
            "<svg prefix='xlink: urn:other f: http://www.w3.org/1999/xlink' xlink:z=1 f:href=2 \
             xlink:href=3><xlink:g></xlink:g></svg>",
        ] {
            let xml = value("datatype='rdf:XMLLiteral'", content);
            let xml = format!(
                "<rdf:RDF xmlns:rdf='{RDF}'><rdf:Description><p xmlns='urn:p:' \
                 rdf:parseType='Literal'>{}</p></rdf:Description></rdf:RDF>",
                xml.value()
            );
            if let Err(error) = crate::formats::parse_rdfxml(&xml, None) {
                panic!("{content}: {error} in {xml}");
            }
        }
    }

    #[test]
    fn test_unusable_values_are_ignored() {
        for html in [
            "<p property='title dc _:x title:&lt; http://e.org/a&lt;b'>A</p>",
            "<p typeof='Person'></p>",
            "<a rel='nofollow noopener' href='http://e.org/'>x</a>",
            "<p rel='dc:title' resource='http://e.org/a b'></p>",
            "<template><p property='dc:title'>A</p></template>",
        ] {
            assert_eq!(read(html), Vec::<String>::new(), "{html}");
        }
        assert_eq!(value("prefix='xsd'", "x"), Literal::new("x"));
        assert_eq!(value("datatype='Unknown'", "x"), Literal::new("x"));
        assert_eq!(
            value("prefix='_: urn:a : urn:b dc urn:c'", "x"),
            Literal::new("x")
        );
    }

    #[test]
    fn test_malformed_html_is_read_as_browsers_do() {
        // The text moves out of the table, and </b> does not end the paragraphs.
        assert_eq!(
            read("\u{FEFF}<b property='dc:a'>1<p property='dc:b'>2</b>3<p property=dc:c>4"),
            [
                "<http://e.org/dir/page> <dc:a> \"1\"",
                "<http://e.org/dir/page> <dc:a> \"2\"",
                "<http://e.org/dir/page> <dc:b> \"23\"",
                "<http://e.org/dir/page> <dc:c> \"4\"",
            ]
        );
        assert_eq!(
            read("<div property='dc:a'><table>x<tr><td>y</table>z</div>"),
            ["<http://e.org/dir/page> <dc:a> \"xyz\""]
        );
        assert_eq!(
            read("<noscript><p property='dc:a'>x</p></noscript>"),
            ["<http://e.org/dir/page> <dc:a> \"x\""]
        );
    }

    #[test]
    fn test_a_resource_has_priority_over_the_place_in_the_page() {
        let typed = |start: &str| {
            let content = "<p property='foaf:name'>Alice</p>";
            let html = format!("{start} property='dc:creator' typeof='foaf:Person'>{content}");
            let triples = parse_rdfa(&html, Some(BASE)).unwrap();
            let name = |t: &&Triple| t.predicate.as_str().ends_with("/name");
            let subject = &triples.iter().find(name).unwrap().subject;
            let is_typed =
                |t: &Triple| t.predicate.as_str().ends_with("#type") && t.subject == *subject;
            assert!(triples.iter().any(is_typed), "{html}");
            subject.to_string()
        };
        assert_eq!(typed("<body resource='urn:alice'"), "<urn:alice>");
        let page = "<http://e.org/dir/page>";
        assert_eq!(typed("<body"), page);
        assert_eq!(typed("<html resource='urn:alice'"), page);
        assert_eq!(typed("<body about='urn:b' resource='urn:a'"), "<urn:b>");
    }

    #[test]
    fn test_a_link_in_the_root_does_not_take_its_type() {
        let html = "<html rel='dc:r' resource='urn:t' typeof='foaf:Document'>";
        let mut expected = vec![
            "<http://e.org/dir/page> <dc:r> <urn:t>".to_owned(),
            format!("<http://e.org/dir/page> <{RDF}type> <http://xmlns.com/foaf/0.1/Document>"),
        ];
        expected.sort();
        assert_eq!(read(html), expected);
    }

    #[test]
    fn test_markup_has_priority_over_content() {
        // See step 11 of RDFa Core, and the rule for `rdf:HTML` in HTML+RDFa.
        for datatype in ["XMLLiteral", "HTML"] {
            let markup = value(&format!("datatype='rdf:{datatype}' content='chosen'"), "a");
            assert_eq!(markup.value(), "a", "{datatype}");
        }
        assert_eq!(
            value("datatype='xsd:date' content='chosen'", "a").value(),
            "chosen"
        );
    }

    #[test]
    fn test_invalid_prefixes_and_languages_count_as_absent() {
        for prefix in ["1", "-a", "a/b", "é1"] {
            for declaration in [
                format!("prefix='{prefix}: urn:x'"),
                format!("xmlns:{prefix}='urn:x'"),
            ] {
                let html = format!("<p {declaration} property='{prefix}:p'>v</p>");
                let triples = parse_rdfa(&html, Some(BASE)).unwrap();
                let is_used = triples.iter().any(|t| t.predicate.as_str() == "urn:xp");
                // HTML ends the name of an attribute at `/`.
                assert_eq!(is_used, prefix == "é1", "{html}");
            }
        }
        for (tag, is_valid) in [
            ("en-US", true),
            ("de-1996", true),
            ("en--US", false),
            ("en-", false),
            ("e1", false),
            ("abcdefghi", false),
        ] {
            let language = value(&format!("lang='{tag}'"), "x");
            assert_eq!(language.language().is_some(), is_valid, "{tag}");
        }
    }

    #[test]
    fn test_labels_of_blank_nodes_are_safe() {
        let labels = ["a/b", "a_2f_b", "a b", "a.", "a-", "é", "", "ab", "a/b"];
        let html: String = labels
            .iter()
            .map(|label| format!("<p about='[_:{label}]' property='dc:a'>x</p>"))
            .collect();
        let triples = parse_rdfa(&html, None).unwrap();
        let lines: String = triples.iter().map(|t| format!("{t}\n")).collect();
        let read = crate::formats::parse_ntriples(&lines).unwrap();
        assert_eq!(read.len(), labels.len());
        let subjects: Vec<_> = read.iter().map(|t| t.subject.to_string()).collect();
        assert_eq!(subjects[0], subjects[8]);
        let different: HashSet<_> = subjects.iter().collect();
        assert_eq!(different.len(), labels.len() - 1);
    }

    #[test]
    fn test_lists_belong_to_their_subject() {
        // The list inside belongs to :b, although no element names it as its subject.
        let html = "<div about='http://a' ><i property='dc:l' inlist>1</i>\
            <p rel='dc:r' resource='http://b'><i property='dc:l' inlist>2</i></p>\
            <i property='dc:l' inlist>3</i></div>";
        let first = format!("[] <{RDF}first>");
        let rest = format!("[] <{RDF}rest>");
        let mut expected = vec![
            "<http://a> <dc:l> []".to_owned(),
            "<http://a> <dc:r> <http://b>".to_owned(),
            "<http://b> <dc:l> []".to_owned(),
            format!("{first} \"1\""),
            format!("{first} \"2\""),
            format!("{first} \"3\""),
            format!("{rest} <{RDF}nil>"),
            format!("{rest} <{RDF}nil>"),
            format!("{rest} []"),
        ];
        expected.sort();
        assert_eq!(read(html), expected);
    }

    #[test]
    fn test_patterns_can_refer_to_each_other() {
        let pattern = |name: &str, copy: &str| {
            format!(
                "<p resource='_:{name}' typeof='rdfa:Pattern'><i property='dc:{name}'>x</i>\
                 <link property='rdfa:copy' href='_:none' resource='_:{copy}'></p>"
            )
        };
        let html = format!(
            "<p about='http://a'><link property='rdfa:copy' resource='_:p'></p>{}{}",
            pattern("p", "q"),
            pattern("q", "p")
        );
        assert_eq!(
            read(&html),
            ["<http://a> <dc:p> \"x\"", "<http://a> <dc:q> \"x\""]
        );
        // What copies a pattern is a pattern too.
        let html = format!(
            "<p about='http://a'><link property='rdfa:copy' resource='_:b'></p>\
             <p about='_:b'><link property='rdfa:copy' resource='_:p'></p>{}",
            pattern("p", "none")
        );
        assert_eq!(
            read(&html),
            [
                "<http://a> <dc:p> \"x\"",
                "<http://a> <http://www.w3.org/ns/rdfa#copy> []"
            ]
        );
    }

    #[test]
    fn test_limits() {
        let parse = |html: &str| tree::Tree::parse_limited(&html.repeat(3_000), 6_010);
        assert!(parse("<b></b>").is_ok());
        assert!(parse("<br id=a>").is_ok());
        let limited = |html: &str, max_items| tree::Tree::parse_limited(html, max_items).is_ok();
        // The document, <html>, <head> and <body>
        assert!(limited("", 4));
        assert!(!limited("", 3));
        for html in ["<html a b>", "<html><html a><html b>", "<body><body a b>"] {
            assert!(limited(html, 6), "{html}");
            assert!(!limited(html, 5), "{html}");
        }
        for html in ["<b></b><i></i>x", "<br id=a class=b>"] {
            let error = parse(html).err().unwrap().to_string();
            assert!(error.contains("6010 elements, texts and attributes"));
        }
        let tree = tree::Tree::parse("<p>&&&&</p>").unwrap();
        let size = tree.html(0, usize::MAX).unwrap().len();
        assert!(tree.html(0, size).is_some());
        assert_eq!(tree.html(0, size - 1), None);
        for datatype in ["HTML", "XMLLiteral"] {
            let text = "&".repeat(1 << 14);
            let content = format!("<b id='{text}'>{text}</b>");
            let value = value(&format!("datatype='rdf:{datatype}'"), &content);
            assert_eq!(value.value().matches("&amp;").count(), 2 << 14);
        }
        // Elements share the text of a namespace that one around them declares.
        let child = "<i prefix='c: urn:c' c:a></i>".repeat(20);
        let html = format!(
            "<p prefix='p: urn:{}'><b p:a>{child}</b></p>",
            "x".repeat(10_000)
        );
        let shared = tree::Tree::parse(&html).unwrap();
        let (_, work) = xml::content(&shared, 0, &Rc::default(), 1 << 20).unwrap();
        assert!(work < 50_000, "{work}");
        // Texts stop at the limit, not after their end.
        assert_eq!(xml::content(&tree, 0, &Rc::default(), 40), None);
        assert_eq!(tree.text(0, 4), Some(("&&&&".to_owned(), 6)));
        assert_eq!(tree.text(0, 3), None);
        let tree = tree::Tree::parse("<p><!-- a---b- --></p>").unwrap();
        let (xml, _) = xml::content(&tree, 0, &Rc::default(), 1_000).unwrap();
        assert!(xml.contains("<!-- a- - -b- -->"), "{xml}");
        let size = xml.find("- -b").unwrap();
        assert_eq!(xml::content(&tree, 0, &Rc::default(), size), None);
        assert!(error(&"<div>".repeat(2_000)).contains("levels deep"));
        assert!(error(&"<template>".repeat(2_000)).contains("levels deep"));
        assert_eq!(read(&"<div>".repeat(500)), Vec::<String>::new());
        let open: String = (0..500).map(|i| format!("<b id={i}>")).collect();
        assert!(error(&format!("<p>{open}{}", "<p>x".repeat(900))).contains("not closed"));
        let nested = "<i property='dc:t'>".repeat(500);
        assert!(error(&format!("{nested}{}", "x".repeat(600_000))).contains("MiB"));
        let copies: String = (0..3_000)
            .map(|i| {
                format!(
                    "<p resource='_:p{i}' typeof='rdfa:Pattern'>\
                     <a property='rdfa:copy' resource='_:p{}'></a></p>\
                     <p about='_:s{i}'><a property='rdfa:copy' resource='_:p{i}'></a></p>",
                    i + 1
                )
            })
            .collect();
        assert!(error(&copies).contains("MiB"));
    }

    #[test]
    fn test_repeated_work_is_limited() {
        let long = "x".repeat(1 << 20);
        let names = |count: usize, prefix: &str| -> String {
            (0..count).map(|i| format!("{prefix}{i} ")).collect()
        };
        let many = |count: usize, html: &str| html.repeat(count);
        for (name, html) in [
            (
                "empty text",
                format!(
                    "{}{}",
                    many(500, "<i property='dc:t'>"),
                    many(40_000, "<br>")
                ),
            ),
            (
                "one attribute with many prefixes",
                format!("<p prefix='{}'>", names(2_200_000, "p").replace(' ', ": u ")),
            ),
            (
                "long prefixes in many scopes",
                format!(
                    "{}{}",
                    many(400, "<div prefix='a: urn:a'>"),
                    many(100, &format!("<i about='{}:b'></i>", "z".repeat(1 << 13)))
                ),
            ),
            (
                "long prefixes in many scopes in XML",
                format!(
                    "{}<div property='dc:x' datatype='rdf:XMLLiteral'>{}",
                    many(400, "<div prefix='a: urn:a'>"),
                    many(100, &format!("<{}:b></i>", "z".repeat(1 << 13)))
                ),
            ),
            (
                "blank nodes without statements",
                format!("<p><b about='_:{}'>x{}", "/".repeat(1 << 20), many(60, "<p>x")),
            ),
            (
                "one attribute with many prefixes in XML",
                format!(
                    "<div property='dc:x' datatype='rdf:XMLLiteral'><p prefix='{}'>",
                    names(2_200_000, "p").replace(' ', ": u ")
                ),
            ),
            (
                "prefixes that the parser repeats",
                format!("<p><b prefix='p: urn:{long}'>x{}", many(300, "<p>x")),
            ),
            (
                "lists",
                format!(
                    "<p rel='{}' inlist>{}",
                    names(4_000, "dc:p"),
                    many(4_000, "<i about='_:a'></i>")
                ),
            ),
            (
                "datatype",
                format!(
                    "<i property='{}' datatype='urn:{long}'>x</i>",
                    names(400, "dc:p")
                ),
            ),
            (
                "language",
                format!(
                    "<i property='{}' lang='{}'>x</i>",
                    names(400, "dc:p"),
                    "a-".repeat(1 << 19) + "a"
                ),
            ),
            (
                "copying subject",
                format!(
                    "<p about='urn:{long}'><link property='rdfa:copy' resource='_:p'></p>\
                     <p resource='_:p' typeof='rdfa:Pattern'><i property='{}'>x</i></p>",
                    names(400, "dc:p")
                ),
            ),
            (
                "expanded names",
                format!(
                    "<div prefix='p: urn:{long}'>{}</div>",
                    many(400, "<i about='p:x'></i>")
                ),
            ),
            (
                "long namespace of many attributes",
                format!(
                    "<div prefix='p: urn:{long}' property='dc:x' datatype='rdf:XMLLiteral'>{}</div>",
                    format!("<i {}></i>", names(200, "p:a")).repeat(300)
                ),
            ),
            (
                "long names of patterns",
                format!(
                    "{}{}",
                    (0..20)
                        .map(|i| {
                            let next = i + 1;
                            format!(
                                "<p resource='urn:{0}{i}' typeof='rdfa:Pattern'>\
                                 <a property='rdfa:copy' href='urn:{0}{next}'></a></p>",
                                &long[..1 << 16]
                            )
                        })
                        .collect::<String>(),
                    (0..200)
                        .map(|i| {
                            format!(
                                "<p about='_:s{i}'><a property='rdfa:copy' href='urn:{}0'></a></p>",
                                &long[..1 << 16]
                            )
                        })
                        .collect::<String>()
                ),
            ),
            (
                "unknown prefixes",
                format!(
                    "{}<i property='{}'>",
                    (0..400)
                        .map(|i| format!("<b prefix='q: urn:{i}'>"))
                        .collect::<String>(),
                    "z:x ".repeat(50_000)
                ),
            ),
            (
                "unknown prefixes in XML",
                format!(
                    "<div property='dc:x' datatype='rdf:XMLLiteral'>{}{}",
                    (0..400)
                        .map(|i| format!("<div prefix='q: urn:{i}'>"))
                        .collect::<String>(),
                    "<z:x></z:x>".repeat(50_000)
                ),
            ),
            (
                "declarations",
                format!(
                    "<p prefix='{}'><i property='dc:x' datatype='rdf:XMLLiteral'>{}</i></p>",
                    (0..20_000)
                        .map(|i| format!("p{i}: urn:{i} "))
                        .collect::<String>(),
                    many(20_000, "<b></b>")
                ),
            ),
        ] {
            let error = error(&html);
            assert!(error.contains("MiB"), "{name}: {error}");
        }
    }
}
