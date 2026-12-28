//! The element tree of an HTML document. `html5ever` reads the grammar.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::io;
use std::rc::Rc;
use std::time::{Duration, Instant};

use html5ever::driver::{parse_document, ParseOpts};
use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::serialize::{serialize, Serialize, SerializeOpts, Serializer, TraversalScope};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tree_builder::TreeBuilderOpts;
use html5ever::{Attribute, QualName};

use crate::formats::ParseErrorInfo;

/// How deep elements can be nested, which is the limit of browsers too. Reading takes time for each
/// open element at each new one.
const MAX_DEPTH: usize = 512;

/// The time to read a document and each MiB of it. Ordinary ones need less than a hundredth of that,
/// but `html5ever` compares each attribute with all others of the element.
const MAX_TIME: Duration = Duration::from_secs(2);

/// The bytes to read between two checks of the limits
const CHUNK: usize = 1_024;

pub enum Data {
    Document,
    Element {
        name: Rc<QualName>,
        attributes: Vec<Attribute>,
    },
    Text(String),
    Comment(String),
}

pub struct Node {
    parent: Option<usize>,
    pub children: Vec<usize>,
    /// The node with the content of a template
    template: Option<usize>,
    pub data: Data,
}

/// The nodes of a document. The first one is the document itself.
pub struct Tree(pub Vec<Node>);

impl Tree {
    pub fn parse(html: &str) -> Result<Self, ParseErrorInfo> {
        let too_deep = || {
            ParseErrorInfo::new(format!(
                "The elements are nested more than {MAX_DEPTH} levels deep"
            ))
        };
        let options = ParseOpts {
            tree_builder: TreeBuilderOpts {
                // Otherwise the content of <noscript> is text.
                scripting_enabled: false,
                ..TreeBuilderOpts::default()
            },
            ..ParseOpts::default()
        };
        let mut parser = parse_document(Sink::default(), options);
        // Elements that are not closed can be repeated in each paragraph.
        let max_nodes = html.len() + CHUNK;
        let mebibytes = u32::try_from(html.len() >> 20).unwrap_or(u32::MAX);
        let max_time = MAX_TIME.saturating_mul(mebibytes.saturating_add(1));
        let start = Instant::now();
        let mut rest = html;
        while !rest.is_empty() {
            let (chunk, after) = rest.split_at(rest.floor_char_boundary(CHUNK));
            parser.process(StrTendril::from_slice(chunk));
            rest = after;
            let sink = &parser.tokenizer.sink.sink;
            if sink.depth.get() > MAX_DEPTH {
                return Err(too_deep());
            }
            if start.elapsed() > max_time {
                return Err(ParseErrorInfo::new(
                    "The HTML takes too long to read, for example because of too many attributes",
                ));
            }
            if sink.nodes.borrow().len() > max_nodes {
                return Err(ParseErrorInfo::new("Too many elements are not closed"));
            }
        }
        let tree = parser.finish();
        // Elements can move while a document is read.
        let mut open = vec![(0, 0)];
        while let Some((node, depth)) = open.pop() {
            if depth > MAX_DEPTH {
                return Err(too_deep());
            }
            let children = tree.content(node).iter();
            open.extend(children.map(|child| (*child, depth + 1)));
        }
        Ok(tree)
    }

    /// The nodes to write for the content of a node. Those of a template are no part of the
    /// document otherwise.
    pub fn content(&self, node: usize) -> &[usize] {
        &self.0[self.0[node].template.unwrap_or(node)].children
    }

    /// The text in a node and in all nodes below it, and the number of these nodes
    pub fn text(&self, node: usize) -> (String, usize) {
        let mut text = String::new();
        let mut count = 0;
        let mut open = vec![node];
        while let Some(node) = open.pop() {
            count += 1;
            let node = &self.0[node];
            if let Data::Text(part) = &node.data {
                text.push_str(part);
            }
            open.extend(node.children.iter().rev());
        }
        (text, count)
    }

    /// The content of a node as HTML
    pub fn html(&self, node: usize) -> Result<String, ParseErrorInfo> {
        let mut html = Vec::new();
        // The text of some elements, such as <style>, has no escapes.
        let name = match &self.0[node].data {
            Data::Element { name, .. } => Some((**name).clone()),
            _ => None,
        };
        let options = SerializeOpts {
            scripting_enabled: false,
            create_missing_parent: true,
            traversal_scope: TraversalScope::ChildrenOnly(name),
        };
        serialize(&mut html, &Content(self, node), options)
            .map_err(|error| ParseErrorInfo::new(error.to_string()))?;
        String::from_utf8(html).map_err(|error| ParseErrorInfo::new(error.to_string()))
    }
}

/// What is in a node, without the node itself
struct Content<'a>(&'a Tree, usize);

impl Serialize for Content<'_> {
    fn serialize<S: Serializer>(&self, serializer: &mut S, _: TraversalScope) -> io::Result<()> {
        let Self(tree, node) = self;
        let mut open = vec![tree.content(*node).iter()];
        let mut names = Vec::new();
        while let Some(children) = open.last_mut() {
            let Some(child) = children.next() else {
                open.pop();
                if let Some(name) = names.pop() {
                    serializer.end_elem(name)?;
                }
                continue;
            };
            match &tree.0[*child].data {
                Data::Document => {}
                Data::Text(text) => serializer.write_text(text)?,
                Data::Comment(text) => serializer.write_comment(text)?,
                Data::Element { name, attributes } => {
                    let attributes = attributes.iter().map(|a| (&a.name, &*a.value));
                    serializer.start_elem((**name).clone(), attributes)?;
                    names.push((**name).clone());
                    open.push(tree.content(*child).iter());
                }
            }
        }
        Ok(())
    }
}

/// Builds the tree in the way in which `html5ever` asks for it
struct Sink {
    nodes: RefCell<Vec<Node>>,
    /// The depth of each node when it was added, and the largest of them
    depths: RefCell<Vec<usize>>,
    depth: Cell<usize>,
}

#[derive(Clone)]
struct Handle {
    node: usize,
    name: Option<Rc<QualName>>,
}

impl Default for Sink {
    fn default() -> Self {
        let document = Node {
            parent: None,
            children: Vec::new(),
            template: None,
            data: Data::Document,
        };
        Self {
            nodes: RefCell::new(vec![document]),
            depths: RefCell::new(vec![0]),
            depth: Cell::new(0),
        }
    }
}

impl Sink {
    fn create(&self, data: Data) -> Handle {
        let name = match &data {
            Data::Element { name, .. } => Some(Rc::clone(name)),
            _ => None,
        };
        let mut nodes = self.nodes.borrow_mut();
        nodes.push(Node {
            parent: None,
            children: Vec::new(),
            template: None,
            data,
        });
        self.depths.borrow_mut().push(0);
        let node = nodes.len() - 1;
        Handle { node, name }
    }

    /// The place of a node in its parent. Nodes are nearly always added and removed at the end.
    fn position(nodes: &[Node], node: usize) -> Option<(usize, usize)> {
        let parent = nodes[node].parent?;
        let mut siblings = nodes[parent].children.iter();
        Some((parent, siblings.rposition(|sibling| *sibling == node)?))
    }

    fn insert(&self, parent: usize, position: usize, child: NodeOrText<Handle>) {
        let child = match child {
            NodeOrText::AppendNode(child) => child.node,
            NodeOrText::AppendText(text) => {
                let mut nodes = self.nodes.borrow_mut();
                let before = position.checked_sub(1).map(|i| nodes[parent].children[i]);
                if let Some(Data::Text(before)) = before.map(|node| &mut nodes[node].data) {
                    before.push_str(&text);
                    return;
                }
                drop(nodes);
                self.create(Data::Text(text.to_string())).node
            }
        };
        let mut nodes = self.nodes.borrow_mut();
        nodes[parent].children.insert(position, child);
        nodes[child].parent = Some(parent);
        let mut depths = self.depths.borrow_mut();
        depths[child] = depths[parent] + 1;
        self.depth.set(self.depth.get().max(depths[child]));
    }
}

impl TreeSink for Sink {
    type Handle = Handle;
    type Output = Tree;
    type ElemName<'a> = &'a QualName;

    fn finish(self) -> Tree {
        Tree(self.nodes.into_inner())
    }

    fn parse_error(&self, _: Cow<'static, str>) {}

    fn get_document(&self) -> Handle {
        Handle {
            node: 0,
            name: None,
        }
    }

    fn elem_name<'a>(&'a self, target: &'a Handle) -> &'a QualName {
        target.name.as_ref().expect("only elements have a name")
    }

    fn create_element(
        &self,
        name: QualName,
        attributes: Vec<Attribute>,
        _: ElementFlags,
    ) -> Handle {
        self.create(Data::Element {
            name: Rc::new(name),
            attributes,
        })
    }

    fn create_comment(&self, text: StrTendril) -> Handle {
        self.create(Data::Comment(text.to_string()))
    }

    /// HTML has no processing instructions; the grammar makes them comments.
    fn create_pi(&self, _: StrTendril, data: StrTendril) -> Handle {
        self.create_comment(data)
    }

    fn append(&self, parent: &Handle, child: NodeOrText<Handle>) {
        let end = self.nodes.borrow()[parent.node].children.len();
        self.insert(parent.node, end, child);
    }

    fn append_based_on_parent_node(
        &self,
        element: &Handle,
        previous: &Handle,
        child: NodeOrText<Handle>,
    ) {
        if self.nodes.borrow()[element.node].parent.is_some() {
            self.append_before_sibling(element, child);
        } else {
            self.append(previous, child);
        }
    }

    fn append_doctype_to_document(&self, _: StrTendril, _: StrTendril, _: StrTendril) {}

    /// The content of a template is no part of the document, so it gets a node outside the tree.
    fn get_template_contents(&self, template: &Handle) -> Handle {
        if let Some(node) = self.nodes.borrow()[template.node].template {
            return Handle { node, name: None };
        }
        let content = self.create(Data::Document);
        self.nodes.borrow_mut()[template.node].template = Some(content.node);
        let mut depths = self.depths.borrow_mut();
        depths[content.node] = depths[template.node];
        content
    }

    fn same_node(&self, x: &Handle, y: &Handle) -> bool {
        x.node == y.node
    }

    fn set_quirks_mode(&self, _: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Handle, new: NodeOrText<Handle>) {
        if let NodeOrText::AppendNode(node) = &new {
            self.remove_from_parent(node);
        }
        let position = Self::position(&self.nodes.borrow(), sibling.node);
        if let Some((parent, position)) = position {
            self.insert(parent, position, new);
        }
    }

    fn add_attrs_if_missing(&self, target: &Handle, new: Vec<Attribute>) {
        if let Data::Element { attributes, .. } = &mut self.nodes.borrow_mut()[target.node].data {
            for attribute in new {
                if attributes.iter().all(|other| other.name != attribute.name) {
                    attributes.push(attribute);
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Handle) {
        let mut nodes = self.nodes.borrow_mut();
        if let Some((parent, position)) = Self::position(&nodes, target.node) {
            nodes[parent].children.remove(position);
            nodes[target.node].parent = None;
        }
    }

    fn reparent_children(&self, node: &Handle, new_parent: &Handle) {
        let mut nodes = self.nodes.borrow_mut();
        let children = std::mem::take(&mut nodes[node.node].children);
        for child in &children {
            nodes[*child].parent = Some(new_parent.node);
        }
        nodes[new_parent.node].children.extend(children);
    }

    /// A shadow root would keep its content out of the document.
    fn allow_declarative_shadow_roots(&self, _: &Handle) -> bool {
        false
    }
}
