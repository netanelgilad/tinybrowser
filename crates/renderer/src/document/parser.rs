use std::cell::RefCell;
use std::rc::Rc;

use crate::dom::tree::NodeId;
use crate::html_parse::{DocumentHandle, HtmlParser, ParseChunk};
use crate::js::Script;
use crate::js::ScriptElementSource;
use crate::js::world::World;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Drive {
    Blocked,
    Idle,
    Finished,
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-write-steps
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteError {
    // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#dom-document-write
    InvalidState,
    Overflow,
}

// https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
pub(crate) fn start(world: &Rc<RefCell<World>>, document: u32) {
    let store = Rc::clone(&world.borrow().runtime.documents);
    let parser = HtmlParser::new(DocumentHandle::new(store, document));
    world
        .borrow()
        .doc_mut()
        .state
        .html_parsers
        .insert(document, parser);
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#script-created-parser
fn start_script_created(world: &Rc<RefCell<World>>, document: u32) {
    let store = Rc::clone(&world.borrow().runtime.documents);
    let parser = HtmlParser::script_created(DocumentHandle::new(store, document));
    world
        .borrow()
        .doc_mut()
        .state
        .html_parsers
        .insert(document, parser);
}

#[must_use]
pub(crate) fn has_parser(world: &Rc<RefCell<World>>, document: u32) -> bool {
    world
        .borrow()
        .doc()
        .state
        .html_parsers
        .contains_key(&document)
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#script-created-parser
#[must_use]
pub(crate) fn network_open(world: &Rc<RefCell<World>>, document: u32) -> bool {
    world
        .borrow()
        .doc()
        .state
        .html_parsers
        .get(&document)
        .is_some_and(|parser| !parser.is_script_created())
}

// https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream
pub(crate) fn push_network(world: &Rc<RefCell<World>>, document: u32, text: &str) {
    let world_ref = world.borrow();
    let doc = world_ref.doc();
    if let Some(parser) = doc.state.html_parsers.get(&document) {
        parser.push_network(text);
    }
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-write-steps
pub(crate) fn write(
    world: &Rc<RefCell<World>>,
    document: u32,
    text: &str,
) -> Result<(), WriteError> {
    let (has_parser, mut blocked) = {
        let world_ref = world.borrow();
        let doc = world_ref.doc();
        if doc.state.throw_on_dynamic_markup_insertion > 0 {
            return Err(WriteError::InvalidState);
        }
        // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#active-parser-was-aborted
        if doc.state.active_parser_aborted {
            return Ok(());
        }
        (
            doc.state.html_parsers.contains_key(&document),
            doc.state.pending_blocking_script.is_some(),
        )
    };
    if !has_parser {
        // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-write-steps — the insertion point is undefined, so the open steps run (unless unload or destructive-write suppression).
        let suppressed = {
            let world_ref = world.borrow();
            let doc = world_ref.doc();
            doc.state.ignore_opens_during_unload > 0 || doc.state.ignore_destructive_writes > 0
        };
        if suppressed {
            return Ok(());
        }
        open(world, document)?;
        blocked = false;
    }
    let accepted = {
        let world_ref = world.borrow();
        let doc = world_ref.doc();
        doc.state
            .html_parsers
            .get(&document)
            .is_some_and(|parser| parser.push_script(text))
    };
    if !accepted {
        return Err(WriteError::Overflow);
    }
    // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-write-steps — process the string now unless a parsing-blocking script is loading.
    if !blocked {
        drive_script(world, document);
    }
    Ok(())
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-open-steps
pub(crate) fn open(world: &Rc<RefCell<World>>, document: u32) -> Result<(), WriteError> {
    {
        let world_ref = world.borrow();
        let doc = world_ref.doc();
        if doc.state.throw_on_dynamic_markup_insertion > 0 {
            return Err(WriteError::InvalidState);
        }
        let has_parser = doc.state.html_parsers.contains_key(&document);
        // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-open-steps
        if has_parser && doc.state.script_nesting_level > 0 {
            return Ok(());
        }
        if doc.state.ignore_opens_during_unload > 0 || doc.state.active_parser_aborted {
            return Ok(());
        }
    }
    {
        let world_ref = world.borrow();
        let mut doc = world_ref.doc_mut();
        doc.state.html_parsers.remove(&document);
        doc.state.parser_end_pending.remove(&document);
        doc.state.active_parser_aborted = false;
        if doc.document == Some(document) {
            doc.state.pending_inline_script = None;
            doc.state.pending_blocking_script = None;
            doc.state.deferred_parser_scripts.clear();
            doc.state.current_script = None;
            doc.base_url = None;
            doc.parser_active = true;
            doc.stream_closed = false;
            doc.deferred_scripts.clear();
            doc.import_map.clear();
        }
    }
    if world.borrow().main_document_id() == Some(document) {
        world.borrow().clear_outbox_for_open();
        // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-open-steps
        world
            .borrow_mut()
            .set_main_ready_state(crate::ReadyState::Loading);
    }
    // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-open-steps
    world.borrow().clear_document_event_targets(document);
    world.borrow().queue_document_opened(document);
    clear_children(world, document);
    start_script_created(world, document);
    Ok(())
}

// https://html.spec.whatwg.org/multipage/parsing.html#the-end
fn clear_children(world: &Rc<RefCell<World>>, document: u32) {
    let store = Rc::clone(&world.borrow().runtime.documents);
    let mut store = store.borrow_mut();
    let Some(parsed) = store.get_mut(document) else {
        return;
    };
    let root = parsed.document.base.root_node().id;
    let mut mutator = parsed.document.base.mutate();
    for child in mutator.child_ids(root) {
        mutator.remove_and_drop_node(child);
    }
    drop(mutator);
    parsed.document.side = crate::documents::SideTables::default();
    // https://html.spec.whatwg.org/multipage/parsing.html#the-initial-insertion-mode
    parsed.quirks_mode = markup5ever::interface::QuirksMode::NoQuirks;
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#closing-the-input-stream
pub(crate) fn close(world: &Rc<RefCell<World>>, document: u32) -> Result<Drive, WriteError> {
    {
        let world_ref = world.borrow();
        let mut doc = world_ref.doc_mut();
        if doc.state.throw_on_dynamic_markup_insertion > 0 {
            return Err(WriteError::InvalidState);
        }
        // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#closing-the-input-stream — only a script-created parser is closed; a network parser ends with its stream.
        if !doc
            .state
            .html_parsers
            .get(&document)
            .is_some_and(HtmlParser::is_script_created)
        {
            return Ok(Drive::Finished);
        }
        // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#closing-the-input-stream — insert the explicit EOF, but wait for a pending parsing-blocking script.
        if doc.state.pending_blocking_script.is_some() {
            // https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream — the script's completion must find the stream already closed so the resumed parser can finish the document.
            if let Some(parser) = doc.state.html_parsers.get_mut(&document) {
                parser.close_network();
            }
            return Ok(Drive::Blocked);
        }
    }
    Ok(close_input(world, document))
}

// https://html.spec.whatwg.org/multipage/parsing.html#the-end
pub(crate) fn close_input(world: &Rc<RefCell<World>>, document: u32) -> Drive {
    {
        let world_ref = world.borrow();
        let mut doc = world_ref.doc_mut();
        let Some(parser) = doc.state.html_parsers.get_mut(&document) else {
            return Drive::Finished;
        };
        parser.close_network();
    }
    drive(world, document)
}

// https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream
pub(crate) fn drive(world: &Rc<RefCell<World>>, document: u32) -> Drive {
    drive_input(world, document, Feed::All)
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-write-steps
pub(crate) fn drive_script(world: &Rc<RefCell<World>>, document: u32) -> Drive {
    drive_input(world, document, Feed::ScriptOnly)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Feed {
    All,
    ScriptOnly,
}

fn drive_input(world: &Rc<RefCell<World>>, document: u32, feed: Feed) -> Drive {
    loop {
        // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes — handlers, base, meta and option selectedness must exist before a parser-inserted script runs.
        drain_inserted(world, document);
        if let Some(pending) = take_pending_inline_script(world, document) {
            if !prepare(world, document, pending) {
                return Drive::Blocked;
            }
            continue;
        }
        if world.borrow().doc().state.pending_blocking_script.is_some() {
            return Drive::Blocked;
        }
        let (chunk, closed) = {
            let world_ref = world.borrow();
            let doc = world_ref.doc();
            let Some(parser) = doc.state.html_parsers.get(&document) else {
                return Drive::Idle;
            };
            if parser.script_pending() {
                (parser.feed_script(), false)
            } else if feed == Feed::ScriptOnly {
                return Drive::Idle;
            } else {
                (parser.feed_network(), parser.network_closed())
            }
        };
        // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
        drain_inserted(world, document);
        match chunk {
            ParseChunk::Script(node) => {
                if !prepare(world, document, node) {
                    return Drive::Blocked;
                }
            }
            ParseChunk::Idle => {
                if closed {
                    finish(world, document);
                    return Drive::Finished;
                }
                return Drive::Idle;
            }
        }
    }
}

fn take_pending_inline_script(
    world: &Rc<RefCell<World>>,
    document: u32,
) -> Option<blitz_traits::node_id::NodeId> {
    let world_ref = world.borrow();
    let mut doc = world_ref.doc_mut();
    match doc.state.pending_inline_script {
        Some((pending_document, node)) if pending_document == document => {
            doc.state.pending_inline_script = None;
            Some(node)
        }
        _ => None,
    }
}

// https://html.spec.whatwg.org/multipage/webappapis.html#fetch-an-inline-module-script-graph
fn inline_module_blocked(world: &Rc<RefCell<World>>, node: NodeId, source: &str) -> bool {
    let world_ref = world.borrow();
    let doc = world_ref.doc();
    let slot = doc.state.nonce_slots.get(&node).map(String::as_str);
    let (nonce, nonceable) = world_ref.document(node).map_or_else(
        || (String::new(), false),
        |parsed| crate::csp::element_nonce(&parsed.document.base, node.node, slot),
    );
    crate::csp::blocks(&doc.policy.csp.check_inline(
        &doc.document_url,
        &crate::csp::InlineScript {
            source,
            nonce: &nonce,
            nonceable,
            parser_inserted: true,
            kind: crate::csp::InlineKind::Script,
        },
    ))
}

// https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
fn prepare(world: &Rc<RefCell<World>>, document: u32, node: blitz_traits::node_id::NodeId) -> bool {
    // https://html.spec.whatwg.org/multipage/document-lifecycle.html#the-document-object — inert documents never run scripts.
    if world.borrow().main_document_id() != Some(document) {
        return true;
    }
    let node = NodeId { document, node };
    let kind = {
        let world_ref = world.borrow();
        if world_ref.doc().sandbox.scripts_disabled() {
            return true;
        }
        crate::js::script_at(&world_ref, node)
    };
    // https://html.spec.whatwg.org/multipage/scripting.html#parser-inserted
    world.borrow_mut().mark_parser_inserted(node);
    match kind {
        Some(Script::Classic(ScriptElementSource::Inline { .. })) => {
            let Some(realm_context) = world.borrow().realm_context.clone() else {
                world.borrow().doc_mut().state.pending_inline_script = Some((document, node.node));
                return false;
            };
            // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-classic-script
            realm_context.with(|ctx| {
                let _ = crate::js::prepare_classic_script(&ctx, node);
            });
            true
        }
        Some(Script::Classic(ScriptElementSource::Src(_))) => {
            // https://html.spec.whatwg.org/multipage/scripting.html#pending-parsing-blocking-script
            world.borrow().doc_mut().state.pending_blocking_script = Some(node);
            world.borrow_mut().queue_script(node);
            false
        }
        // https://html.spec.whatwg.org/multipage/webappapis.html#parse-an-import-map-string
        Some(Script::ImportMap(ScriptElementSource::Inline { source, .. })) => {
            prepare_import_map(world, node, &source);
            true
        }
        // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-when-the-document-has-finished-parsing
        Some(Script::Module(ScriptElementSource::Inline { source, line })) => {
            prepare_inline_module(world, node, &source, line);
            true
        }
        Some(Script::Module(_) | Script::ImportMap(_)) => {
            world
                .borrow()
                .doc_mut()
                .state
                .deferred_parser_scripts
                .push(node);
            true
        }
        None => true,
    }
}

// https://html.spec.whatwg.org/multipage/webappapis.html#parse-an-import-map-string
fn prepare_import_map(world: &Rc<RefCell<World>>, node: NodeId, source: &str) {
    let (violations, base) = {
        let world_ref = world.borrow();
        let doc = world_ref.doc();
        let slot = doc.state.nonce_slots.get(&node).map(String::as_str);
        let (nonce, nonceable) = world_ref.document(node).map_or_else(
            || (String::new(), false),
            |parsed| crate::csp::element_nonce(&parsed.document.base, node.node, slot),
        );
        let mut violations = doc.policy.csp.check_inline(
            &doc.document_url,
            &crate::csp::InlineScript {
                source,
                nonce: &nonce,
                nonceable,
                parser_inserted: true,
                kind: crate::csp::InlineKind::Script,
            },
        );
        for violation in &mut violations {
            violation.element = Some(node.to_raw());
        }
        let base = doc
            .base_url
            .clone()
            .unwrap_or_else(|| doc.document_url.clone());
        (violations, base)
    };
    if !violations.is_empty() {
        world
            .borrow_mut()
            .queue_csp_violations(Some(node), violations.clone());
    }
    if !crate::csp::blocks(&violations)
        && let Ok(map) = crate::js::modules::ImportMap::parse(source, &base)
    {
        world.borrow().doc_mut().import_map.merge(map);
    }
}

// https://html.spec.whatwg.org/multipage/webappapis.html#fetch-an-inline-module-script-graph
fn prepare_inline_module(world: &Rc<RefCell<World>>, node: NodeId, source: &str, line: u32) {
    if !inline_module_blocked(world, node, source)
        && let Some((name, base_url)) = {
            let world_ref = world.borrow();
            let doc = world_ref.doc();
            let name =
                url::Url::parse(&format!("{}#inline-module-{node:?}", doc.document_url)).ok();
            let base_url = doc
                .base_url
                .clone()
                .unwrap_or_else(|| doc.document_url.clone());
            name.map(|name| (name, base_url))
        }
    {
        crate::js::modules::prefetch_inline_module(world, node, &name, source, &base_url, line);
    }
    world
        .borrow()
        .doc_mut()
        .state
        .deferred_parser_scripts
        .push(node);
}

// https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
pub(crate) fn drain_inserted(world: &Rc<RefCell<World>>, document: u32) {
    let nodes = {
        let world_ref = world.borrow();
        let mut doc = world_ref.doc_mut();
        doc.state
            .html_parsers
            .get_mut(&document)
            .map_or_default(|parser| parser.take_inserted_nodes())
    };
    process_inserted(world, document, nodes);
}

enum InsertedKind {
    Other,
    Option,
    Input,
    Base,
    Meta,
    Iframe,
}

struct InsertedNode {
    id: NodeId,
    handler: bool,
    kind: InsertedKind,
}

// https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
fn process_inserted(
    world: &Rc<RefCell<World>>,
    document: u32,
    nodes: Vec<blitz_traits::node_id::NodeId>,
) {
    if nodes.is_empty() {
        return;
    }
    let inserted: Vec<InsertedNode> = {
        let world_ref = world.borrow();
        let Some(parsed) = world_ref.document(NodeId::from_raw((document, 0))) else {
            return;
        };
        let base = &parsed.document.base;
        let mut inserted = Vec::new();
        for node in nodes {
            let Some(tree) = base.get_node(node) else {
                continue;
            };
            let Some(element) = tree.data.downcast_element() else {
                continue;
            };
            let id = NodeId { document, node };
            let handler = element.attrs.iter().any(|attribute| {
                attribute.name.ns == markup5ever::ns!()
                    && crate::dom::tree::is_handler_attribute_name(attribute.name.local.as_ref())
            });
            let kind = if !crate::dom::tree::is_connected(base, node) {
                InsertedKind::Other
            } else if crate::dom::tree::is_html_element(base, node, "option") {
                InsertedKind::Option
            } else if crate::dom::tree::is_html_element(base, node, "input") {
                InsertedKind::Input
            } else if crate::dom::tree::is_html_element(base, node, "base") {
                InsertedKind::Base
            } else if crate::dom::tree::is_html_element(base, node, "meta") {
                InsertedKind::Meta
            } else if crate::dom::tree::is_child_navigable_container(base, node) {
                InsertedKind::Iframe
            } else {
                InsertedKind::Other
            };
            inserted.push(InsertedNode { id, handler, kind });
        }
        inserted
    };
    // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-content-attributes
    let context = world.borrow().realm_context.clone();
    if let Some(context) = context {
        for node in inserted.iter().filter(|node| node.handler) {
            context.with(|ctx| {
                let _ = crate::js::install_parsed_handlers(&ctx, node.id);
            });
        }
    }
    // https://html.spec.whatwg.org/multipage/form-elements.html#the-select-element
    let options: Vec<blitz_traits::node_id::NodeId> = inserted
        .iter()
        .filter(|node| matches!(node.kind, InsertedKind::Option))
        .map(|node| node.id.node)
        .collect();
    if !options.is_empty() {
        let world_ref = world.borrow();
        if let Some(mut parsed) = world_ref.document_mut_by_id(document) {
            crate::dom::forms::options_inserted(&mut parsed, options);
        }
    }
    // https://html.spec.whatwg.org/multipage/input.html#value-sanitization-algorithm
    let inputs: Vec<blitz_traits::node_id::NodeId> = inserted
        .iter()
        .filter(|node| matches!(node.kind, InsertedKind::Input))
        .map(|node| node.id.node)
        .collect();
    if !inputs.is_empty() {
        let world_ref = world.borrow();
        if let Some(mut parsed) = world_ref.document_mut_by_id(document) {
            for input in inputs {
                crate::dom::input::sync_sanitized_value(&mut parsed.document, input);
            }
        }
    }
    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
    for node in inserted
        .iter()
        .filter(|node| matches!(node.kind, InsertedKind::Iframe))
    {
        crate::js::world::World::materialize_iframe(world, node.id);
    }
    // https://html.spec.whatwg.org/multipage/semantics.html#the-base-element
    // https://html.spec.whatwg.org/multipage/semantics.html#meta-referrer
    // https://w3c.github.io/webappsec-csp/#meta-element
    let mut world_ref = world.borrow_mut();
    for node in inserted {
        match node.kind {
            InsertedKind::Base => {
                world_ref.apply_base_element(node.id);
            }
            InsertedKind::Meta => {
                world_ref.apply_meta_referrer(node.id);
                world_ref.apply_meta_policy(node.id);
            }
            InsertedKind::Iframe
            | InsertedKind::Other
            | InsertedKind::Option
            | InsertedKind::Input => {}
        }
    }
}

// https://html.spec.whatwg.org/multipage/parsing.html#abort-a-parser
pub(crate) fn abort(world: &Rc<RefCell<World>>, document: u32) {
    let world_ref = world.borrow();
    let mut doc = world_ref.doc_mut();
    doc.state.active_parser_aborted = true;
    doc.state.html_parsers.remove(&document);
}

// https://html.spec.whatwg.org/multipage/parsing.html#the-end
fn finish(world: &Rc<RefCell<World>>, document: u32) {
    let inserted = {
        let world_ref = world.borrow();
        let mut doc = world_ref.doc_mut();
        let Some(parser) = doc.state.html_parsers.remove(&document) else {
            return;
        };
        parser.finish();
        let inserted = parser.take_inserted_nodes();
        if doc.document == Some(document) {
            doc.state.parser_end_pending.insert(document);
            doc.stream_closed = true;
        }
        inserted
    };
    process_inserted(world, document, inserted);
}
