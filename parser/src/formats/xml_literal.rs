//! XML literals in RDF/XML
//!
//! `oxrdfxml` copies the content of a property with `rdf:parseType="Literal"` in a way that is not
//! always XML: it can repeat a namespace declaration, leave a quote unescaped, or keep a reference
//! to an entity that the literal does not declare. This pass replaces the property by one with a
//! datatype and the content as text, in the form of Exclusive XML Canonicalization with comments.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::attributes::Attribute;
use quick_xml::events::{BytesStart, BytesText, Event};
use quick_xml::name::{QName, ResolveResult};
use quick_xml::reader::{NsReader, Reader};
use quick_xml::XmlVersion;

use super::common::{expansion_limit, reach_limit, ParseErrorInfo};
use crate::results::{is_qualified_name, is_xml};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
/// The namespaces of the prefixes `xml` and `xmlns`, which are reserved for them
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS: &str = "http://www.w3.org/2000/xmlns/";

/// How many times its size the entity references of a document can expand to, plus 1 MiB
const MAX_ENTITY_EXPANSION: usize = 20;

/// How deep elements can be nested. The parser looks for the base IRI and the language of an element
/// in all elements around it.
const MAX_DEPTH: usize = 1_024;

/// Rewrite the XML literals of an RDF/XML document.
///
/// Entity declarations that contain references are an error: entities that use each other can
/// expand a short document to any size. Repeated references to a long entity are limited too.
pub(super) fn rewrite<'i>(
    input: &'i str,
    base: Option<&str>,
) -> Result<Cow<'i, str>, ParseErrorInfo> {
    let mut pass = Pass {
        reader: NsReader::from_str(input),
        entities: HashMap::new(),
        version: XmlVersion::Implicit1_0,
    };
    check_depth(input)?;
    pass.check_names(input, base)?;
    if !input.contains("parseType") && !input.contains("<!DOCTYPE") {
        return Ok(Cow::Borrowed(input));
    }
    pass.reader.config_mut().check_comments = true;
    let mut has_doctype = false;
    let mut output = String::new();
    let mut copied = 0;
    loop {
        let start = pass.position();
        let event = pass.reader.read_event().map_err(error)?;
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Eof => break,
            Event::Decl(declaration) => {
                pass.version = declaration.xml_version().map_err(error)?;
            }
            Event::DocType(doctype) => {
                if std::mem::replace(&mut has_doctype, true) {
                    return Err(error("The document has more than one DOCTYPE"));
                }
                pass.read_entities(&doctype.xml_content(pass.version))?;
                pass.check_expansion(input)?;
                pass.check_names(input, base)?;
            }
            Event::Start(tag) | Event::Empty(tag) => {
                let Some(tag_text) = pass.literal_tag(&tag)? else {
                    continue;
                };
                output.push_str(&input[copied..start]);
                output.push_str(&tag_text);
                if !empty {
                    let literal = pass.canonical_content()?;
                    check_characters(&literal)?;
                    escape(&mut output, &literal, TEXT);
                }
                output.push_str("</");
                output.push_str(tag.name().into_inner());
                output.push('>');
                copied = pass.position();
            }
            _ => {}
        }
    }
    if copied == 0 {
        return Ok(Cow::Borrowed(input));
    }
    output.push_str(&input[copied..]);
    Ok(Cow::Owned(output))
}

fn check_depth(input: &str) -> Result<(), ParseErrorInfo> {
    let mut reader = Reader::from_str(input);
    let mut depth: usize = 0;
    loop {
        let event = reader.read_event().map_err(error)?;
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            Event::Eof => return Ok(()),
            _ => {}
        }
        let is_too_deep = match event {
            Event::Empty(_) => depth >= MAX_DEPTH,
            _ => depth > MAX_DEPTH,
        };
        if is_too_deep {
            return Err(error(format!(
                "The elements are nested more than {MAX_DEPTH} levels deep"
            )));
        }
    }
}

/// The reader also accepts a start tag such as `a b="1"c="2"`.
fn has_spaces_between_attributes(tag: &str) -> bool {
    let mut quote = None;
    let mut after_value = false;
    for c in tag.chars() {
        if std::mem::take(&mut after_value) && !c.is_ascii_whitespace() {
            return false;
        }
        if quote == Some(c) {
            quote = None;
            after_value = true;
        } else if quote.is_none() && matches!(c, '"' | '\'') {
            quote = Some(c);
        }
    }
    true
}

/// The reader accepts any character, also as a reference.
fn check_characters(text: &str) -> Result<(), ParseErrorInfo> {
    match text.chars().find(|c| !is_xml(*c)) {
        Some(c) => Err(error(format!("XML cannot contain the character {c:?}"))),
        None => Ok(()),
    }
}

fn error(error: impl std::fmt::Display) -> ParseErrorInfo {
    ParseErrorInfo::new(error.to_string())
}

struct Pass<'i> {
    reader: NsReader<&'i [u8]>,
    entities: HashMap<String, String>,
    version: XmlVersion,
}

impl Pass<'_> {
    fn position(&self) -> usize {
        usize::try_from(self.reader.buffer_position()).expect("a position in the input")
    }

    /// Read declarations such as `<!ENTITY name "value">` in the way of `oxrdfxml`, which reports
    /// those it does not support.
    fn read_entities(&mut self, doctype: &str) -> Result<(), ParseErrorInfo> {
        for part in doctype.split('<') {
            let Some(declaration) = part.strip_prefix("!ENTITY") else {
                continue;
            };
            if declaration.contains('&') {
                return Err(error(
                    "Entity declarations with references (&) are not supported",
                ));
            }
            let declaration = declaration.trim_start();
            let declaration = declaration.strip_prefix('%').unwrap_or(declaration);
            let Some((name, rest)) = declaration.trim_start().split_once(char::is_whitespace)
            else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(quote @ ('"' | '\'')) = rest.chars().next() else {
                continue;
            };
            if let Some((value, _)) = rest[1..].split_once(quote) {
                self.entities.insert(name.to_owned(), value.to_owned());
            }
        }
        Ok(())
    }

    /// Check the size of the document after its references are replaced. The usual entities for
    /// namespaces make it a few times larger.
    fn check_expansion(&self, input: &str) -> Result<(), ParseErrorInfo> {
        let limit = MAX_ENTITY_EXPANSION * input.len() + 1024 * 1024;
        let lengths: HashMap<&str, usize> = self
            .entities
            .iter()
            .map(|(name, value)| (name.as_str(), escaped_len(value)))
            .collect();
        let mut expanded: usize = 0;
        for rest in input.split('&').skip(1) {
            let name = rest.split_once(';').map(|(name, _)| name);
            expanded += name.and_then(|name| lengths.get(name)).unwrap_or(&0);
            if expanded > limit {
                return Err(error(format!(
                    "The entity references of the document expand to more than {limit} bytes, the \
                     most that is supported for its size"
                )));
            }
        }
        Ok(())
    }

    /// Check the size of the names after their prefixes are replaced. The parser and the canonical
    /// form have copies of a namespace, base IRI or language for each element and attribute.
    fn check_names(&self, input: &str, base: Option<&str>) -> Result<(), ParseErrorInfo> {
        // `xml:base` is an absolute IRI for the parser, so nested ones do not add up.
        let mut longest = base.map_or(0, escaped_len);
        let mut uses = 0;
        let mut reader = Reader::from_str(input);
        loop {
            let event = reader.read_event().map_err(error)?;
            let tag: &str = match &event {
                Event::Start(tag) | Event::Empty(tag) => {
                    for attribute in tag.attributes() {
                        let attribute = attribute.map_err(error)?;
                        let name = attribute.key.into_inner();
                        if !name.starts_with("xmlns") && name != "xml:base" && name != "xml:lang" {
                            continue;
                        }
                        // An unknown entity is an error of the parser.
                        let length = self
                            .value(&attribute)
                            .map_or(attribute.value.len(), |value| escaped_len(&value));
                        longest = longest.max(length);
                    }
                    tag
                }
                Event::End(tag) => tag,
                Event::Eof => break,
                _ => continue,
            };
            uses += 1 + tag.bytes().filter(|b| matches!(b, b':' | b'=')).count();
        }
        if longest.saturating_mul(uses) > expansion_limit(input) {
            reach_limit();
            return Err(error(format!(
                "The document has {uses} names and a namespace, base IRI or language of {longest} \
                 bytes. Use a shorter one"
            )));
        }
        Ok(())
    }

    fn value(&self, attribute: &Attribute<'_>) -> Result<String, ParseErrorInfo> {
        if attribute.value.contains('<') {
            return Err(error("An XML attribute cannot contain <"));
        }
        attribute
            .normalized_value_with(self.version, 1, |name| self.entity(name))
            .map(Cow::into_owned)
            .map_err(error)
    }

    fn entity(&self, name: &str) -> Option<&str> {
        resolve_xml_entity(name).or_else(|| self.entities.get(name).map(String::as_str))
    }

    /// The namespace of a prefix, or of names without one for `""`.
    fn namespace(&self, prefix: &str) -> Result<String, ParseErrorInfo> {
        // The resolver only reads the prefix of a name.
        let name = if prefix.is_empty() {
            "x".to_owned()
        } else {
            format!("{prefix}:x")
        };
        match self.reader.resolver().resolve_element(QName(&name)).0 {
            ResolveResult::Bound(namespace) => {
                // The resolver keeps the text of the declaration.
                self.value(&Attribute {
                    key: QName("xmlns"),
                    value: Cow::Borrowed(namespace.into_inner()),
                })
            }
            ResolveResult::Unbound => Ok(String::new()),
            ResolveResult::Unknown(prefix) => {
                Err(error(format!("The XML prefix {prefix} is not declared")))
            }
        }
    }

    /// The start tag of a property with an XML literal, with a datatype in place of
    /// `rdf:parseType`. Any value except `Resource`, `Collection` and `Triple` means `Literal`.
    fn literal_tag(&self, tag: &BytesStart<'_>) -> Result<Option<String>, ParseErrorInfo> {
        let mut output = format!("<{}", tag.name().into_inner());
        let mut is_literal = false;
        let mut other = None;
        for attribute in tag.attributes() {
            let attribute = attribute.map_err(error)?;
            let key = attribute.key.into_inner();
            if let Some(prefix) = key.strip_suffix(":parseType") {
                if self.namespace(prefix)? == RDF {
                    if matches!(
                        &*self.value(&attribute)?,
                        "Resource" | "Collection" | "Triple"
                    ) {
                        return Ok(None);
                    }
                    is_literal = true;
                    output.push_str(&format!(" {prefix}:datatype=\"{RDF}XMLLiteral\""));
                    continue;
                }
            }
            if let Some((prefix, local)) = key.split_once(':') {
                let is_allowed =
                    matches!(local, "ID" | "annotation" | "annotationNodeID" | "version")
                        && self.namespace(prefix)? == RDF;
                if !is_allowed && prefix != "xml" && prefix != "xmlns" {
                    other = Some(key.to_owned());
                }
            }
            let quote = if attribute.value.contains('"') {
                '\''
            } else {
                '"'
            };
            output.push_str(&format!(" {key}={quote}{}{quote}", attribute.value));
        }
        output.push('>');
        match other {
            Some(name) if is_literal => Err(error(format!(
                "The attribute {name} is not allowed on a property with an XML literal"
            ))),
            _ => Ok(is_literal.then_some(output)),
        }
    }

    /// Read up to the end of the current element and return its content in canonical form.
    fn canonical_content(&mut self) -> Result<String, ParseErrorInfo> {
        let mut output = String::new();
        // The namespaces that the output declares for each prefix, innermost last, and the
        // prefixes that each open element declares.
        let mut declared: HashMap<String, Vec<String>> = HashMap::new();
        let mut open: Vec<Vec<String>> = Vec::new();
        loop {
            let event = self.reader.read_event().map_err(error)?;
            let empty = matches!(event, Event::Empty(_));
            match event {
                Event::Start(tag) | Event::Empty(tag) => {
                    let prefixes = self.write_start(&tag, &mut declared, &mut output)?;
                    if empty {
                        write_end(tag.name(), prefixes, &mut declared, &mut output);
                    } else {
                        open.push(prefixes);
                    }
                }
                Event::End(tag) => {
                    let Some(prefixes) = open.pop() else {
                        return Ok(output);
                    };
                    write_end(tag.name(), prefixes, &mut declared, &mut output);
                }
                Event::Text(text) => {
                    if text.contains("]]>") {
                        return Err(error("XML text cannot contain ]]>"));
                    }
                    escape(&mut output, &text.xml_content(self.version), TEXT);
                }
                Event::CData(text) => {
                    escape(&mut output, &text.xml_content(self.version), TEXT);
                }
                Event::GeneralRef(reference) => {
                    if let Some(c) = reference.resolve_char_ref().map_err(error)? {
                        escape(&mut output, c.encode_utf8(&mut [0; 4]), TEXT);
                    } else {
                        let name = reference.xml_content(self.version);
                        let value = self
                            .entity(&name)
                            .ok_or_else(|| error(format!("The XML entity {name} is unknown")))?;
                        escape(&mut output, value, TEXT);
                    }
                }
                Event::Comment(text) => {
                    output.push_str(&format!("<!--{}-->", text.xml_content(self.version)));
                }
                Event::PI(text) => {
                    // The reader checks no name, and line ends are normalized as in text.
                    let text = BytesText::from_escaped(&*text).xml_content(self.version);
                    let (target, data) = text
                        .split_once(|c: char| c.is_ascii_whitespace())
                        .unwrap_or((&text, ""));
                    if !is_qualified_name(target)
                        || target.contains(':')
                        || target.eq_ignore_ascii_case("xml")
                    {
                        return Err(error(format!("The XML instruction {target} is not valid")));
                    }
                    let data = data.trim_ascii_start();
                    let space = if data.is_empty() { "" } else { " " };
                    output.push_str(&format!("<?{target}{space}{data}?>"));
                }
                Event::Decl(_) | Event::DocType(_) => {
                    return Err(error("An XML literal cannot contain a declaration"));
                }
                Event::Eof => return Err(error("The document ends inside an XML literal")),
            }
        }
    }

    /// Write a start tag and return the prefixes that it declares.
    fn write_start(
        &self,
        tag: &BytesStart<'_>,
        declared: &mut HashMap<String, Vec<String>>,
        output: &mut String,
    ) -> Result<Vec<String>, ParseErrorInfo> {
        let name = tag.name().into_inner();
        // The reader accepts any text as a name.
        let check = |name: &str| {
            if is_qualified_name(name) && !name.starts_with("xmlns:") {
                Ok(())
            } else {
                Err(error(format!("The XML name {name} is not valid")))
            }
        };
        check(name)?;
        if !has_spaces_between_attributes(tag) {
            return Err(error(format!(
                "The attributes of the XML element {name} need spaces between them"
            )));
        }
        let mut used = BTreeSet::from([name.split_once(':').map_or("", |(prefix, _)| prefix)]);
        let mut attributes = Vec::new();
        for attribute in tag.attributes() {
            let attribute = attribute.map_err(error)?;
            let key = attribute.key.into_inner();
            if key == "xmlns" {
                let namespace = self.value(&attribute)?;
                check_characters(&namespace)?;
                // The reader checks this only for declarations of a prefix.
                if [XML, XMLNS].contains(&&*namespace) {
                    return Err(error(format!(
                        "{namespace} cannot be the default namespace"
                    )));
                }
                continue;
            }
            if let Some(prefix) = key.strip_prefix("xmlns:") {
                // The output has only the declarations that it uses, so no later parser sees the
                // others.
                let is_name = is_qualified_name(prefix) && !prefix.contains(':');
                let namespace = self.value(&attribute)?;
                check_characters(&namespace)?;
                let is_empty = namespace.is_empty();
                if !is_name || (is_empty && !matches!(self.version, XmlVersion::Explicit1_1)) {
                    return Err(error(format!("The XML declaration of {key} is not valid")));
                }
                continue;
            }
            check(key)?;
            let (namespace, local) = match key.split_once(':') {
                Some((prefix, local)) => {
                    used.insert(prefix);
                    (self.namespace(prefix)?, local)
                }
                None => (String::new(), key),
            };
            attributes.push((namespace, local, key, self.value(&attribute)?));
        }
        attributes.sort_unstable();
        if attributes
            .windows(2)
            .any(|a| a[0].0 == a[1].0 && a[0].1 == a[1].1)
        {
            return Err(error(format!(
                "The XML element {name} repeats an attribute"
            )));
        }

        output.push('<');
        output.push_str(name);
        let mut prefixes = Vec::new();
        for prefix in used {
            // `xml` is always declared.
            if prefix == "xml" {
                continue;
            }
            let namespace = self.namespace(prefix)?;
            let outer = declared.get(prefix).and_then(|stack| stack.last());
            if outer.map_or("", String::as_str) == namespace {
                continue;
            }
            output.push_str(if prefix.is_empty() {
                " xmlns"
            } else {
                " xmlns:"
            });
            output.push_str(prefix);
            output.push_str("=\"");
            escape(output, &namespace, ATTRIBUTE);
            output.push('"');
            declared
                .entry(prefix.to_owned())
                .or_default()
                .push(namespace);
            prefixes.push(prefix.to_owned());
        }
        for (_, _, key, value) in attributes {
            output.push_str(&format!(" {key}=\""));
            escape(output, &value, ATTRIBUTE);
            output.push('"');
        }
        output.push('>');
        Ok(prefixes)
    }
}

fn write_end(
    name: QName<'_>,
    prefixes: Vec<String>,
    declared: &mut HashMap<String, Vec<String>>,
    output: &mut String,
) {
    for prefix in prefixes {
        declared.get_mut(&prefix).and_then(Vec::pop);
    }
    output.push_str(&format!("</{}>", name.into_inner()));
}

/// The most that `text` can take in an XML literal, which has it in canonical form and escaped again
fn escaped_len(text: &str) -> usize {
    let special = |b: &&u8| matches!(b, b'&' | b'<' | b'>' | b'"' | b'\t' | b'\n' | b'\r');
    text.len() + 9 * text.as_bytes().iter().filter(special).count()
}

/// The characters that canonical XML escapes in text and in attributes
const TEXT: &[char] = &['&', '<', '>', '\r'];
const ATTRIBUTE: &[char] = &['&', '<', '"', '\t', '\n', '\r'];

fn escape(output: &mut String, mut text: &str, special: &[char]) {
    while let Some(at) = text.find(special) {
        output.push_str(&text[..at]);
        output.push_str(match text.as_bytes()[at] {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\t' => "&#x9;",
            b'\n' => "&#xA;",
            _ => "&#xD;",
        });
        text = &text[at + 1..];
    }
    output.push_str(text);
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use crate::formats::parse_rdfxml;

    /// The XML literal that the parser reads from the content of a property.
    fn literal(content: &str) -> Result<String, String> {
        let data = format!(
            "<!DOCTYPE rdf:RDF [<!ENTITY x \"a 'b'\"><!ENTITY rdf \
             \"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">]>\
             <r:RDF xmlns:r=\"&rdf;\" xmlns:e=\"urn:e:\" xml:lang=\"en\"><e:T>\
             <e:p r:parseType=\"Literal\">{content}</e:p></e:T></r:RDF>"
        );
        let triples = parse_rdfxml(&data, None).map_err(|e| e.to_string())?;
        assert_eq!(triples.len(), 2);
        let literal = triples[1].object().as_literal().expect("a literal");
        assert_eq!(
            literal.datatype().as_str(),
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#XMLLiteral"
        );
        Ok(literal.value().to_owned())
    }

    #[test]
    fn test_content_becomes_canonical() {
        for (content, expected) in [
            ("", ""),
            (" \n ", " \n "),
            ("a <br/> b", "a <br></br> b"),
            ("<?pi  a\r\nb\rc ?><?pi?>", "<?pi a\nb\nc ?><?pi?>"),
            ("<!--a\r\n-b-->", "<!--a\n-b-->"),
            ("<xmlns/>", "<xmlns></xmlns>"),
            ("&x; &lt;&#13;&amp;&gt;\"", "a 'b' &lt;&#xD;&amp;&gt;\""),
            ("<![CDATA[<raw> &x;]]>", "&lt;raw&gt; &amp;x;"),
            (
                "<b t='say \"hi\"&#10;'/>",
                "<b t=\"say &quot;hi&quot;&#xA;\"></b>",
            ),
            ("<b t=\"&x;\"/>", "<b t=\"a 'b'\"></b>"),
            ("<!-- c --><?pi d?>", "<!-- c --><?pi d?>"),
            (
                "<z:a xmlns:z='urn:z'><z:b/></z:a>",
                "<z:a xmlns:z=\"urn:z\"><z:b></z:b></z:a>",
            ),
            (
                "<e:a/><e:a/>",
                "<e:a xmlns:e=\"urn:e:\"></e:a><e:a xmlns:e=\"urn:e:\"></e:a>",
            ),
            (
                "<a xmlns='urn:d'><b xmlns=''/><c/></a>",
                "<a xmlns=\"urn:d\"><b xmlns=\"\"></b><c></c></a>",
            ),
            (
                "<a b='1' e:a='2' xml:lang='de' a='3'/>",
                "<a xmlns:e=\"urn:e:\" a=\"3\" b=\"1\" xml:lang=\"de\" e:a=\"2\"></a>",
            ),
            // A property inside a literal is text.
            (
                "<e:p r:parseType='Literal'/>",
                "<e:p xmlns:e=\"urn:e:\" xmlns:r=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
              r:parseType=\"Literal\"></e:p>",
            ),
        ] {
            assert_eq!(literal(content).as_deref(), Ok(expected), "{content}");
        }
    }

    #[test]
    fn test_content_that_is_not_xml_is_an_error() {
        for content in [
            "<a>",
            "</a>",
            "&unknown;",
            "<u:a/>",
            "<a u:b=''/>",
            "<a b='' b=''/>",
            "<a xmlns:f='urn:e:' e:b='' f:b=''/>",
            "<!DOCTYPE a>",
            "<a/b/>",
            "<xmlns:a/>",
            "<!--a--b-->",
            "<!--a--->",
            "<?1 a?>",
            "<?xMl a?>",
            "<?a:b c?>",
            "<a 1='2'/>",
            "<e:a:b/>",
            "]]>",
            "<a>x]]>y</a>",
            "\u{1}",
            "&#x1;",
            "<a b='&#x1;'/>",
            "<a b='<'/>",
            "<a b='\"'c=''/>",
            "<!--\u{FFFE}-->",
            "<?a \u{1}?>",
            "<![CDATA[\u{1}]]>",
        ] {
            let result = literal(content);
            assert!(result.is_err(), "{content}: {result:?}");
        }
    }

    #[test]
    fn test_the_end_of_cdata_can_be_escaped_in_text() {
        let expected = Ok("]]&gt;".to_owned());
        for content in ["]]&gt;", "]]&#62;", "<![CDATA[]]]]><![CDATA[>]]>"] {
            assert_eq!(literal(content), expected, "{content}");
        }
    }

    #[test]
    fn test_unused_namespaces_of_a_literal_are_checked() {
        let read = |declaration: &str| literal(&format!("<a {declaration}/>"));
        for declaration in ["xmlns:n='urn:&amp;'", "xmlns:n='urn:n'", "xmlns=''"] {
            assert!(read(declaration).is_ok(), "{declaration}");
        }
        for declaration in [
            "xmlns:n='urn:&unknown;'",
            "xmlns='urn:&unknown;'",
            "xmlns:n='a&b'",
            "xmlns:n=''",
            "xmlns:1='urn:n'",
            "xmlns:a:b='urn:n'",
            "xmlns:='urn:n'",
            "xmlns:n='&#1;'",
            "xmlns='&#1;'",
            "xmlns:n='<'",
            "xmlns='http://www.w3.org/XML/1998/namespace'",
            "xmlns='http://www.w3.org/2000/xmlns/'",
        ] {
            assert!(read(declaration).is_err(), "{declaration}");
        }
    }

    #[test]
    fn test_other_properties_keep_their_meaning() {
        let read = |property: &str| {
            parse_rdfxml(
                &format!(
                    "<r:RDF xmlns:r=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
                     xmlns:e=\"urn:e:\" xmlns:o=\"urn:o:\"><r:Description r:about=\"urn:s\">\
                     {property}</r:Description></r:RDF>"
                ),
                Some("urn:base"),
            )
            .map(|triples| triples.len())
            .map_err(|e| e.to_string())
        };
        assert_eq!(
            read("<e:p r:parseType='Resource'><e:q>1</e:q></e:p>"),
            Ok(2)
        );
        assert_eq!(read("<e:p r:parseType='Collection'/>"), Ok(1));
        assert_eq!(read("<e:p r:parseType='other'><b/></e:p>"), Ok(1));
        assert_eq!(read("<e:p r:ID='i' r:parseType='Literal'>a</e:p>"), Ok(5));
        assert_eq!(
            read("<e:p r:parseType='Literal'/><e:p r:parseType='Literal'>a</e:p>"),
            Ok(2)
        );
        for property in [
            "<e:p r:parseType='Literal' r:resource='urn:x'/>",
            "<e:p r:parseType='Literal' r:datatype='urn:x'>a</e:p>",
            "<e:p r:parseType='Literal' e:q='1'>a</e:p>",
            "<e:p><e:T r:parseType='Literal'>a</e:T></e:p>",
        ] {
            let result = read(property);
            assert!(result.is_err(), "{property}: {result:?}");
        }
    }
}
