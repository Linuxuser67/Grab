//! Apply a bounded DASH MPD Patch document to an MPD document.
//!
//! ISO/IEC 23009-1 clause 5.15 declares `PatchLocation` on the MPD; the
//! DASH-IF MPD Patch document carries `add`, `replace` and `remove`
//! operations, each with an XPath-like `@sel` selector. Grab evaluates only a
//! conservative selector subset:
//!
//! - an optional leading `/`, then `/`-separated element steps starting at
//!   `MPD`;
//! - each step is an unprefixed element name with zero or more predicates:
//!   `[@name='value']` / `[@name="value"]` (exact attribute match) or `[N]`
//!   (1-based position among the same-named siblings left by the earlier
//!   predicates of that step);
//! - a final `@name` step targets one existing attribute.
//!
//! `//`, `*`, `.`, `..`, `text()`, node tests, functions, unions, namespace
//! prefixes and escaped predicate values are rejected, as is replacing or
//! removing the document root. A selector must match exactly one node.
//!
//! `add` appends one payload element as the last child of its target element;
//! `replace` swaps one element or sets one attribute; `remove` deletes one
//! element or attribute. Payload elements must be unprefixed DASH MPD
//! elements. Applying a patch is bounded by the caller's deadline and byte
//! budget, and the patched document must still fit the manifest size limit.

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

use super::DashError;
use crate::manifest::MAX_MANIFEST_BYTES;

/// The DASH MPD namespace shared by the MPD and its patch payloads.
const DASH_MPD_NAMESPACE: &str = "urn:mpeg:dash:schema:mpd:2011";
const MPD_ROOT: &str = "MPD";
const PATCH_ROOT: &str = "Patch";
/// Cap on one selector: predicates and steps repeat into the resolved path.
const MAX_SELECTOR_BYTES: usize = 1024;
/// Cap on element steps in one selector (a trailing attribute step is extra).
const MAX_SELECTOR_STEPS: usize = 16;
/// Cap on predicates attached to one selector step.
const MAX_SELECTOR_PREDICATES: usize = 8;
/// Maximum XML nesting retained while patching.
const MAX_PATCH_XML_DEPTH: usize = 64;
/// Maximum untrusted XML namespace bindings held in scope at once.
const MAX_XML_NAMESPACE_BINDINGS: usize = 64;
/// Maximum XML elements retained while patching.
const MAX_PATCH_XML_ELEMENTS: usize = 200_000;
/// Maximum XML attributes retained while patching.
const MAX_PATCH_XML_ATTRIBUTES: usize = 400_000;

/// One parsed MPD Patch document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PatchDocument {
    operations: Vec<PatchOperation>,
    /// `@originalMpdId`, verified against the MPD being patched when present.
    original_mpd_id: Option<String>,
}

impl PatchDocument {
    /// Parse a patch document, retaining only supported operations.
    pub(super) fn parse(body: &[u8]) -> Result<Self, DashError> {
        let root = parse_document(body, NamespaceMode::Patch)?;
        if root.name != PATCH_ROOT {
            return Err(DashError::Parse);
        }
        let mut original_mpd_id = None;
        for (name, value) in &root.attributes {
            // `@mpdId` and `@publishTime` describe the result; only the
            // identity of the document this patch applies to is enforced.
            if name.as_str() == "originalMpdId" && !value.is_empty() {
                original_mpd_id = Some(value.clone());
            }
        }
        let mut operations = Vec::new();
        for node in &root.children {
            match node {
                PatchNode::Text(text) if text.trim().is_empty() => {}
                PatchNode::Text(_) => return Err(DashError::Parse),
                PatchNode::Element(element) => {
                    operations.push(PatchOperation::parse(element)?);
                }
            }
        }
        if operations.is_empty() {
            return Err(DashError::Parse);
        }
        Ok(Self {
            operations,
            original_mpd_id,
        })
    }

    pub(super) fn operation_count(&self) -> usize {
        self.operations.len()
    }
}

/// One `add`, `replace` or `remove` operation.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PatchOperation {
    kind: PatchOperationKind,
    selector: Selector,
    payload: Vec<PatchNode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PatchOperationKind {
    Add,
    Replace,
    Remove,
}

impl PatchOperation {
    fn parse(element: &PatchElement) -> Result<Self, DashError> {
        let kind = match element.name.as_str() {
            "add" => PatchOperationKind::Add,
            "replace" => PatchOperationKind::Replace,
            "remove" => PatchOperationKind::Remove,
            _ => return Err(DashError::Parse),
        };
        let mut selector = None;
        for (name, value) in &element.attributes {
            match name.as_str() {
                "sel" => selector = Some(parse_selector(value)?),
                // `@type` is a producer hint about the payload; the payload's
                // own element name is authoritative.
                "type" => {}
                _ => return Err(DashError::Parse),
            }
        }
        let selector = selector.ok_or(DashError::Parse)?;
        let payload = element.children.clone();
        if kind == PatchOperationKind::Remove && payload.iter().any(PatchNode::is_content) {
            return Err(DashError::Parse);
        }
        if kind != PatchOperationKind::Remove {
            validate_payload(&payload)?;
        }
        Ok(Self {
            kind,
            selector,
            payload,
        })
    }
}

/// A bounded XML tree of the MPD being patched.
///
/// Element and attribute names are kept as written so the untouched parts of
/// the document serialize back unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MpdDocument {
    root: PatchElement,
}

impl MpdDocument {
    /// Parse the MPD XML into a bounded tree.
    pub(super) fn parse(body: &str) -> Result<Self, DashError> {
        let root = parse_document(body.as_bytes(), NamespaceMode::Mpd)?;
        if root.name != MPD_ROOT {
            return Err(DashError::Parse);
        }
        Ok(Self { root })
    }

    /// Apply every operation of one patch document in order.
    ///
    /// `mpd_id` is the MPD's current `@id`; a patch naming a different
    /// `@originalMpdId` is refused instead of being applied to the wrong MPD.
    pub(super) fn apply(
        &mut self,
        document: &PatchDocument,
        mpd_id: Option<&str>,
    ) -> Result<(), DashError> {
        if let Some(original) = &document.original_mpd_id
            && mpd_id != Some(original.as_str())
        {
            return Err(DashError::UnsupportedAddressing);
        }
        for operation in &document.operations {
            self.apply_operation(operation)?;
        }
        Ok(())
    }

    /// Drop `PatchLocation` after a successful patch: this lookup patches once.
    pub(super) fn remove_patch_locations(&mut self) {
        self.root.children.retain(|node| {
            !matches!(node, PatchNode::Element(element) if element.name.as_str() == "PatchLocation")
        });
    }

    /// Serialize the tree back to XML within the manifest size limit.
    pub(super) fn to_xml(&self) -> Result<String, DashError> {
        let mut output = String::new();
        write_element(&mut output, &self.root)?;
        Ok(output)
    }

    fn apply_operation(&mut self, operation: &PatchOperation) -> Result<(), DashError> {
        let selection = operation.selector.resolve(&self.root)?;
        match (operation.kind, &selection.target) {
            (PatchOperationKind::Add, SelectionTarget::Element) => {
                let payload = payload_element(&operation.payload)?;
                let target = element_mut(&mut self.root, &selection.path)?;
                target.children.push(PatchNode::Element(payload));
            }
            (PatchOperationKind::Add, SelectionTarget::Attribute(_)) => {
                return Err(DashError::UnsupportedAddressing);
            }
            (PatchOperationKind::Replace, SelectionTarget::Element) => {
                let payload = payload_element(&operation.payload)?;
                let (index, parent_path) = selection
                    .path
                    .split_last()
                    .ok_or(DashError::UnsupportedAddressing)?;
                let parent = element_mut(&mut self.root, parent_path)?;
                let slot = parent
                    .children
                    .get_mut(*index)
                    .ok_or(DashError::UnsupportedAddressing)?;
                *slot = PatchNode::Element(payload);
            }
            (PatchOperationKind::Replace, SelectionTarget::Attribute(name)) => {
                let value = payload_text(&operation.payload)?;
                let target = element_mut(&mut self.root, &selection.path)?;
                target.set_attribute(name, value)?;
            }
            (PatchOperationKind::Remove, SelectionTarget::Element) => {
                let (index, parent_path) = selection
                    .path
                    .split_last()
                    .ok_or(DashError::UnsupportedAddressing)?;
                let parent = element_mut(&mut self.root, parent_path)?;
                if *index >= parent.children.len() {
                    return Err(DashError::UnsupportedAddressing);
                }
                parent.children.remove(*index);
            }
            (PatchOperationKind::Remove, SelectionTarget::Attribute(name)) => {
                let target = element_mut(&mut self.root, &selection.path)?;
                target.remove_attribute(name)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PatchNode {
    Element(PatchElement),
    Text(String),
}

impl PatchNode {
    fn is_content(&self) -> bool {
        match self {
            Self::Element(_) => true,
            Self::Text(text) => !text.trim().is_empty(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PatchElement {
    /// Qualified name as written (for example `Period` or `cenc:pssh`).
    name: String,
    attributes: Vec<(String, String)>,
    children: Vec<PatchNode>,
}

impl PatchElement {
    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key.as_str() == name)
            .map(|(_, value)| value.as_str())
    }

    fn set_attribute(&mut self, name: &str, value: String) -> Result<(), DashError> {
        let attribute = self
            .attributes
            .iter_mut()
            .find(|(key, _)| key.as_str() == name)
            .ok_or(DashError::UnsupportedAddressing)?;
        attribute.1 = value;
        Ok(())
    }

    fn remove_attribute(&mut self, name: &str) -> Result<(), DashError> {
        let index = self
            .attributes
            .iter()
            .position(|(key, _)| key.as_str() == name)
            .ok_or(DashError::UnsupportedAddressing)?;
        self.attributes.remove(index);
        Ok(())
    }
}

/// One parsed `@sel` selector.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Selector {
    steps: Vec<SelectorStep>,
    target: SelectionTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SelectionTarget {
    Element,
    Attribute(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectorStep {
    name: String,
    predicates: Vec<SelectorPredicate>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SelectorPredicate {
    Attribute { name: String, value: String },
    Position(usize),
}

/// The unique node a selector resolved to, as child indexes from the root.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Selection {
    path: Vec<usize>,
    target: SelectionTarget,
}

impl Selector {
    fn resolve(&self, root: &PatchElement) -> Result<Selection, DashError> {
        let (first, rest) = self
            .steps
            .split_first()
            .ok_or(DashError::UnsupportedAddressing)?;
        if !root_matches(root, first) {
            return Err(DashError::UnsupportedAddressing);
        }
        let mut path = Vec::new();
        let mut current = root;
        for step in rest {
            let candidates = matching_children(current, step)?;
            let index = match candidates.as_slice() {
                [index] => *index,
                _ => return Err(DashError::UnsupportedAddressing),
            };
            path.push(index);
            current = child_element(current, index)?;
        }
        let target = match &self.target {
            SelectionTarget::Element => SelectionTarget::Element,
            SelectionTarget::Attribute(name) => {
                if current.attribute(name).is_none() {
                    return Err(DashError::UnsupportedAddressing);
                }
                SelectionTarget::Attribute(name.clone())
            }
        };
        Ok(Selection { path, target })
    }
}

fn parse_selector(text: &str) -> Result<Selector, DashError> {
    if text.len() > MAX_SELECTOR_BYTES {
        return Err(DashError::LimitExceeded);
    }
    let bytes = text.as_bytes();
    let mut position = 0;
    if bytes.first() == Some(&b'/') {
        position += 1;
    }
    let mut steps = Vec::new();
    let mut target = SelectionTarget::Element;
    loop {
        if bytes.get(position) == Some(&b'@') {
            position += 1;
            let name = parse_selector_name(text, bytes, &mut position)?;
            // The root namespace declaration is never a patch target.
            if name == "xmlns" || position != bytes.len() {
                return Err(DashError::UnsupportedAddressing);
            }
            target = SelectionTarget::Attribute(name);
            break;
        }
        let name = parse_selector_name(text, bytes, &mut position)?;
        let mut predicates = Vec::new();
        while bytes.get(position) == Some(&b'[') {
            position += 1;
            if bytes.get(position) == Some(&b'@') {
                position += 1;
                let attribute = parse_selector_name(text, bytes, &mut position)?;
                if attribute == "xmlns" || bytes.get(position) != Some(&b'=') {
                    return Err(DashError::UnsupportedAddressing);
                }
                position += 1;
                let quote = bytes
                    .get(position)
                    .copied()
                    .ok_or(DashError::UnsupportedAddressing)?;
                if quote != b'\'' && quote != b'"' {
                    return Err(DashError::UnsupportedAddressing);
                }
                position += 1;
                let value_start = position;
                while bytes.get(position).is_some_and(|byte| *byte != quote) {
                    position += 1;
                }
                if position >= bytes.len() {
                    return Err(DashError::UnsupportedAddressing);
                }
                let value = &text[value_start..position];
                position += 1;
                if bytes.get(position) != Some(&b']') {
                    return Err(DashError::UnsupportedAddressing);
                }
                position += 1;
                predicates.push(SelectorPredicate::Attribute {
                    name: attribute,
                    value: value.to_string(),
                });
            } else {
                let start = position;
                while bytes
                    .get(position)
                    .is_some_and(|byte| byte.is_ascii_digit())
                {
                    position += 1;
                }
                if start == position || bytes.get(position) != Some(&b']') {
                    return Err(DashError::UnsupportedAddressing);
                }
                let selected = text[start..position]
                    .parse::<usize>()
                    .map_err(|_| DashError::UnsupportedAddressing)?;
                position += 1;
                if selected == 0 {
                    return Err(DashError::UnsupportedAddressing);
                }
                predicates.push(SelectorPredicate::Position(selected));
            }
            if predicates.len() > MAX_SELECTOR_PREDICATES {
                return Err(DashError::LimitExceeded);
            }
        }
        steps.push(SelectorStep { name, predicates });
        if steps.len() > MAX_SELECTOR_STEPS {
            return Err(DashError::LimitExceeded);
        }
        match bytes.get(position) {
            Some(&b'/') => position += 1,
            None => break,
            _ => return Err(DashError::UnsupportedAddressing),
        }
    }
    if steps.first().is_none_or(|step| step.name != MPD_ROOT) {
        return Err(DashError::UnsupportedAddressing);
    }
    Ok(Selector { steps, target })
}

fn parse_selector_name(
    text: &str,
    bytes: &[u8],
    position: &mut usize,
) -> Result<String, DashError> {
    let start = *position;
    let first = bytes
        .get(*position)
        .copied()
        .ok_or(DashError::UnsupportedAddressing)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return Err(DashError::UnsupportedAddressing);
    }
    *position += 1;
    while bytes
        .get(*position)
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-' | b'.'))
    {
        *position += 1;
    }
    Ok(text[start..*position].to_string())
}

/// Match the document root against the first selector step.
fn root_matches(root: &PatchElement, step: &SelectorStep) -> bool {
    if root.name != step.name {
        return false;
    }
    let mut matched = true;
    for predicate in &step.predicates {
        match predicate {
            SelectorPredicate::Attribute { name, value } => {
                matched &= root.attribute(name) == Some(value.as_str());
            }
            // The root is the only candidate of its name.
            SelectorPredicate::Position(position) => matched &= *position == 1,
        }
    }
    matched
}

/// Same-named child indexes left by this step's predicates, in document order.
fn matching_children(element: &PatchElement, step: &SelectorStep) -> Result<Vec<usize>, DashError> {
    let mut candidates: Vec<usize> = element
        .children
        .iter()
        .enumerate()
        .filter_map(|(index, node)| match node {
            PatchNode::Element(child) if child.name == step.name => Some(index),
            _ => None,
        })
        .collect();
    for predicate in &step.predicates {
        match predicate {
            SelectorPredicate::Attribute { name, value } => candidates.retain(|index| {
                child_element(element, *index)
                    .is_ok_and(|child| child.attribute(name) == Some(value.as_str()))
            }),
            SelectorPredicate::Position(position) => {
                if *position > candidates.len() {
                    return Err(DashError::UnsupportedAddressing);
                }
                let selected = candidates[*position - 1];
                candidates = vec![selected];
            }
        }
    }
    Ok(candidates)
}

fn child_element(element: &PatchElement, index: usize) -> Result<&PatchElement, DashError> {
    match element.children.get(index) {
        Some(PatchNode::Element(child)) => Ok(child),
        _ => Err(DashError::UnsupportedAddressing),
    }
}

fn element_mut<'a>(
    element: &'a mut PatchElement,
    path: &[usize],
) -> Result<&'a mut PatchElement, DashError> {
    let mut current = element;
    for index in path {
        current = match current.children.get_mut(*index) {
            Some(PatchNode::Element(child)) => child,
            _ => return Err(DashError::UnsupportedAddressing),
        };
    }
    Ok(current)
}

/// The single payload element of an `add` or element `replace`.
fn payload_element(payload: &[PatchNode]) -> Result<PatchElement, DashError> {
    let mut selected = None;
    for node in payload {
        match node {
            PatchNode::Element(element) if selected.is_none() => selected = Some(element.clone()),
            PatchNode::Element(_) => return Err(DashError::UnsupportedAddressing),
            PatchNode::Text(text) if text.trim().is_empty() => {}
            PatchNode::Text(_) => return Err(DashError::UnsupportedAddressing),
        }
    }
    selected.ok_or(DashError::UnsupportedAddressing)
}

/// The text payload of an attribute `replace`, trimmed of XML indentation.
fn payload_text(payload: &[PatchNode]) -> Result<String, DashError> {
    let mut text = String::new();
    for node in payload {
        match node {
            PatchNode::Text(part) => text.push_str(part),
            PatchNode::Element(_) => return Err(DashError::UnsupportedAddressing),
        }
    }
    Ok(text.trim().to_string())
}

/// Payload elements are written into the MPD: no prefixes, no foreign names.
fn validate_payload(payload: &[PatchNode]) -> Result<(), DashError> {
    for node in payload {
        if let PatchNode::Element(element) = node {
            validate_payload_element(element)?;
        }
    }
    Ok(())
}

fn validate_payload_element(element: &PatchElement) -> Result<(), DashError> {
    if element.name.contains(':') {
        return Err(DashError::UnsupportedAddressing);
    }
    if element
        .attributes
        .iter()
        .any(|(name, _)| name.contains(':'))
    {
        return Err(DashError::UnsupportedAddressing);
    }
    for child in &element.children {
        if let PatchNode::Element(child) = child {
            validate_payload_element(child)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NamespaceMode {
    /// Keep the MPD's own names and namespace declarations as written.
    Mpd,
    /// Accept only DASH MPD elements and drop namespace declarations.
    Patch,
}

/// Counters bounding one XML tree parse.
struct TreeBudget {
    elements: usize,
    attributes: usize,
}

fn parse_document(body: &[u8], mode: NamespaceMode) -> Result<PatchElement, DashError> {
    let mut reader = NsReader::from_reader(body);
    reader
        .resolver_mut()
        .set_max_namespace_bindings(MAX_XML_NAMESPACE_BINDINGS);
    let mut buffer = Vec::new();
    let mut stack: Vec<PatchElement> = Vec::new();
    let mut root: Option<PatchElement> = None;
    let mut budget = TreeBudget {
        elements: 0,
        attributes: 0,
    };

    loop {
        let (namespace, event) = reader
            .read_resolved_event_into(&mut buffer)
            .map_err(|_| DashError::Parse)?;
        match event {
            Event::Start(start) => {
                let element = patch_element(&start, &namespace, mode, stack.len(), &mut budget)?;
                stack.push(element);
            }
            Event::Empty(start) => {
                let element = patch_element(&start, &namespace, mode, stack.len(), &mut budget)?;
                push_element(&mut stack, &mut root, element)?;
            }
            Event::End(_) => {
                let element = stack.pop().ok_or(DashError::Parse)?;
                push_element(&mut stack, &mut root, element)?;
            }
            Event::Text(text) => {
                let content = text.xml_content(XmlVersion::Implicit1_0);
                match stack.last_mut() {
                    Some(parent) => parent.children.push(PatchNode::Text(content.into_owned())),
                    None if content.trim().is_empty() => {}
                    None => return Err(DashError::Parse),
                }
            }
            Event::GeneralRef(reference) => {
                let resolved = reference.resolve_char_ref().map_err(|_| DashError::Parse)?;
                let character = match resolved {
                    Some(character) => character.to_string(),
                    None => quick_xml::escape::resolve_predefined_entity(reference.as_ref())
                        .ok_or(DashError::Parse)?
                        .to_string(),
                };
                match stack.last_mut() {
                    Some(parent) => parent.children.push(PatchNode::Text(character)),
                    None => return Err(DashError::Parse),
                }
            }
            Event::CData(_) | Event::DocType(_) => return Err(DashError::Parse),
            Event::Decl(_) | Event::Comment(_) | Event::PI(_) => {}
            Event::Eof => break,
        }
        buffer.clear();
    }

    if !stack.is_empty() {
        return Err(DashError::Parse);
    }
    root.ok_or(DashError::Parse)
}

fn push_element(
    stack: &mut [PatchElement],
    root: &mut Option<PatchElement>,
    element: PatchElement,
) -> Result<(), DashError> {
    match stack.last_mut() {
        Some(parent) => parent.children.push(PatchNode::Element(element)),
        None if root.is_none() => *root = Some(element),
        None => return Err(DashError::Parse),
    }
    Ok(())
}

fn patch_element(
    start: &BytesStart<'_>,
    namespace: &ResolveResult<'_>,
    mode: NamespaceMode,
    depth: usize,
    budget: &mut TreeBudget,
) -> Result<PatchElement, DashError> {
    if depth >= MAX_PATCH_XML_DEPTH {
        return Err(DashError::LimitExceeded);
    }
    budget.elements = budget
        .elements
        .checked_add(1)
        .filter(|elements| *elements <= MAX_PATCH_XML_ELEMENTS)
        .ok_or(DashError::LimitExceeded)?;
    if mode == NamespaceMode::Patch
        && !matches!(namespace, ResolveResult::Bound(space) if space.as_ref() == DASH_MPD_NAMESPACE)
    {
        return Err(DashError::UnsupportedAddressing);
    }

    let name = start.name().as_ref().to_string();
    if mode == NamespaceMode::Patch && name.contains(':') {
        return Err(DashError::UnsupportedAddressing);
    }
    let mut attributes = Vec::new();
    for attribute in start.attributes() {
        let attribute = attribute.map_err(|_| DashError::Parse)?;
        let key = attribute.key.as_ref();
        if mode == NamespaceMode::Patch && (key == "xmlns" || key.starts_with("xmlns:")) {
            continue;
        }
        budget.attributes = budget
            .attributes
            .checked_add(1)
            .filter(|attributes| *attributes <= MAX_PATCH_XML_ATTRIBUTES)
            .ok_or(DashError::LimitExceeded)?;
        let value = attribute
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|_| DashError::Parse)?;
        attributes.push((key.to_string(), value.into_owned()));
    }
    Ok(PatchElement {
        name,
        attributes,
        children: Vec::new(),
    })
}

fn write_element(output: &mut String, element: &PatchElement) -> Result<(), DashError> {
    output.push('<');
    output.push_str(&element.name);
    for (name, value) in &element.attributes {
        output.push(' ');
        output.push_str(name);
        output.push_str("=\"");
        escape_attribute(output, value);
        output.push('"');
    }
    if element.children.is_empty() {
        output.push_str("/>");
        return check_size(output.as_str());
    }
    output.push('>');
    for child in &element.children {
        match child {
            PatchNode::Element(child) => write_element(output, child)?,
            PatchNode::Text(text) => {
                escape_text(output, text);
                check_size(output.as_str())?;
            }
        }
    }
    output.push_str("</");
    output.push_str(&element.name);
    output.push('>');
    check_size(output.as_str())
}

fn check_size(output: &str) -> Result<(), DashError> {
    if output.len() > MAX_MANIFEST_BYTES {
        return Err(DashError::LimitExceeded);
    }
    Ok(())
}

fn escape_text(output: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            _ => output.push(character),
        }
    }
}

fn escape_attribute(output: &mut String, value: &str) {
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '"' => output.push_str("&quot;"),
            _ => output.push(character),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MPD: &str = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" id="manifest-1" type="static" mediaPresentationDuration="PT2S">
  <PatchLocation ttl="60">https://cdn.example.test/patch.xml</PatchLocation>
  <Period id="p1" duration="PT2S">
    <AdaptationSet id="a1" contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="1" media="s-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
      <Representation id="v2" bandwidth="2000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    const PATCH: &str = r#"<Patch xmlns="urn:mpeg:dash:schema:mpd:2011" originalMpdId="manifest-1">
  <add sel="MPD/Period[@id='p1']/AdaptationSet[@id='a1']">
    <Representation id="v3" bandwidth="3000"/>
  </add>
  <add sel="MPD/Period[@id='p1']">
    <AdaptationSet id="a2" contentType="audio" mimeType="audio/mp4">
      <Representation id="a1" bandwidth="128000"/>
    </AdaptationSet>
  </add>
  <replace sel="MPD/Period[@id='p1']/AdaptationSet[@id='a1']/Representation[@id='v1']/@bandwidth">1500</replace>
  <remove sel="MPD/Period[@id='p1']/AdaptationSet[@id='a1']/Representation[@id='v2']"/>
</Patch>"#;

    fn apply(patch: &str, mpd_id: Option<&str>) -> Result<String, DashError> {
        let mut document = MpdDocument::parse(MPD)?;
        let patch = PatchDocument::parse(patch.as_bytes())?;
        document.apply(&patch, mpd_id)?;
        document.remove_patch_locations();
        document.to_xml()
    }

    #[test]
    fn selector_accepts_a_bounded_element_and_attribute_chain() {
        let selector = parse_selector(
            "MPD/Period[@id='p1']/AdaptationSet[2]/Representation[@id=\"v1\"]/@bandwidth",
        )
        .expect("the conservative subset is accepted");
        assert_eq!(selector.steps.len(), 4);
        assert_eq!(
            selector.target,
            SelectionTarget::Attribute("bandwidth".to_string())
        );
    }

    #[test]
    fn selector_rejects_xpath_outside_the_subset() {
        for selector in [
            "Period",
            "MPD//Period",
            "MPD/Period/*",
            "MPD/../Period",
            "MPD/./Period",
            "MPD/Period/text()",
            "MPD/Period[@id]",
            "MPD/Period[@id='p1'",
            "MPD/Period[0]",
            "MPD/Period[@xmlns='x']",
            "MPD/@xmlns",
            "MPD/",
        ] {
            assert!(
                parse_selector(selector).is_err(),
                "selector must be rejected: {selector}"
            );
        }
    }

    #[test]
    fn applies_add_replace_and_remove() {
        let patched = apply(PATCH, Some("manifest-1")).expect("apply the patch");
        assert!(patched.contains(r#"<Representation id="v3" bandwidth="3000"/>"#));
        assert!(
            patched.contains(r#"<AdaptationSet id="a2" contentType="audio" mimeType="audio/mp4">"#)
        );
        assert!(
            patched.contains(r#"<Representation id="a1" bandwidth="128000"/>"#),
            "a nested payload element is added with its parent"
        );
        assert!(patched.contains(r#"<Representation id="v1" bandwidth="1500"/>"#));
        assert!(!patched.contains(r#"id="v2""#));
        assert!(!patched.contains("PatchLocation"));
    }

    #[test]
    fn rejects_a_patch_for_another_mpd_id() {
        assert_eq!(
            apply(PATCH, Some("other")),
            Err(DashError::UnsupportedAddressing)
        );
        assert_eq!(apply(PATCH, None), Err(DashError::UnsupportedAddressing));
    }

    #[test]
    fn rejects_removing_the_document_root() {
        let patch = r#"<Patch xmlns="urn:mpeg:dash:schema:mpd:2011"><remove sel="MPD"/></Patch>"#;
        assert_eq!(
            apply(patch, Some("manifest-1")),
            Err(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn rejects_a_missing_target() {
        let patch = r#"<Patch xmlns="urn:mpeg:dash:schema:mpd:2011"><replace sel="MPD/Period[@id='missing']/@duration">PT1S</replace></Patch>"#;
        assert_eq!(
            apply(patch, Some("manifest-1")),
            Err(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn rejects_a_payload_outside_the_dash_namespace() {
        let patch = r#"<Patch xmlns="urn:mpeg:dash:schema:mpd:2011"><add sel="MPD/Period"><Other xmlns="urn:example:other"/></add></Patch>"#;
        assert_eq!(
            apply(patch, Some("manifest-1")),
            Err(DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn re_serialized_document_round_trips() {
        let patched = apply(PATCH, Some("manifest-1")).expect("apply the patch");
        let parsed = MpdDocument::parse(&patched).expect("the patched MPD parses again");
        assert_eq!(
            parsed.to_xml().expect("serialize again"),
            patched,
            "serialization is stable"
        );
    }

    fn mpd_with_namespace_prefixes(extra_prefixes: usize) -> String {
        let declarations = (0..extra_prefixes)
            .map(|index| format!("xmlns:p{index}=\"urn:p{index}\""))
            .collect::<Vec<_>>()
            .join(" ");
        format!(r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" {declarations}/>"#)
    }

    #[test]
    fn mpd_patch_parser_rejects_excessive_namespace_bindings() {
        let at_limit = mpd_with_namespace_prefixes(63);
        assert!(
            MpdDocument::parse(&at_limit).is_ok(),
            "the configured namespace limit includes the default DASH namespace"
        );

        let over_limit = mpd_with_namespace_prefixes(64);
        assert!(
            MpdDocument::parse(&over_limit).is_err(),
            "the patch parser must reject more than 64 in-scope namespace bindings"
        );
    }
}
