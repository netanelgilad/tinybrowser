use super::{
    FromJs, HANDLER_ATTRIBUTES, OptString, WINDOW_HANDLER_NAMES, WebIdlString, child_value,
    deref_weak, is_window_reflecting_handler, make_weak, realm_registry,
    schedule_mutation_delivery, string_value, throw_dom, with_node_data, world, world_for_node,
    wrap_node,
};
use enumerated::Enumerated;

use std::cell::RefCell;
use std::collections::HashSet;

use std::rc::Rc;

use blitz_dom::Dirtiness;
use markup5ever::{LocalName, QualName};

use crate::documents::JournalEntry;
use crate::dom::tree::{NodeId, qualified_name};
use crate::js::world::{
    AttrAttachError, AttrState, EventTargetKey, FrameNavigation, Handle, NavigationTarget, World,
};
use crate::names::qualified_name_eq;

use rquickjs::{Class, Ctx, Exception, Object, Persistent, Result, Value, class::Trace};

use super::node::core::node_generated;
use crate::js::events::{
    JsEvent, add_listener_parsed, dispatch_event, event_target_generated, listener_callback,
    listener_options, remove_capture, remove_listener_parsed,
};

// https://dom.spec.whatwg.org/#interface-domtokenlist
// https://html.spec.whatwg.org/multipage/iframe-embed-object.html#dom-iframe-sandbox
#[derive(Trace, rquickjs::JsLifetime)]
pub struct JsTokenList {
    pub(crate) element: Handle,
    // https://dom.spec.whatwg.org/#concept-dtl-update
    #[qjs(skip_trace)]
    pub(crate) attribute: LocalName,
}

include!(concat!(env!("OUT_DIR"), "/DOMTokenList.rs"));

impl JsTokenList {
    // https://dom.spec.whatwg.org/#concept-node-adopt
    fn live_element(&self, ctx: &Ctx<'_>) -> Result<NodeId> {
        Ok(world(ctx)?
            .borrow_mut()
            .registry()
            .borrow_mut()
            .live_node_id(self.element.0))
    }
}

impl<'js> dom_token_list_generated::DOMTokenList<'js> for JsTokenList {
    // https://dom.spec.whatwg.org/#dom-domtokenlist-length
    fn get_length(&self, ctx: &Ctx<'js>) -> Result<usize> {
        Ok(token_list_tokens(ctx, self.live_element(ctx)?, &self.attribute)?.len())
    }

    // https://dom.spec.whatwg.org/#dom-domtokenlist-value
    fn get_value(&self, ctx: &Ctx<'js>) -> Result<rquickjs::String<'js>> {
        let element = self.live_element(ctx)?;
        let world = world(ctx)?;
        let value = world
            .borrow()
            .document(element)
            .and_then(|parsed| {
                crate::dom::tree::attr(&parsed.document.base, element.node, self.attribute.as_ref())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_default();
        rquickjs::String::from_str(ctx.clone(), &value)
    }

    fn set_value(&self, ctx: &Ctx<'js>, value: rquickjs::String<'js>) -> Result<()> {
        write_tokens(
            ctx,
            self.live_element(ctx)?,
            &self.attribute,
            &value.to_string()?,
        )
    }

    // https://dom.spec.whatwg.org/#dom-domtokenlist-item
    fn item(&self, ctx: Ctx<'js>, index: u32) -> Result<Option<rquickjs::String<'js>>> {
        let tokens = token_list_tokens(&ctx, self.live_element(&ctx)?, &self.attribute)?;
        match usize::try_from(index)
            .ok()
            .and_then(|index| tokens.get(index))
        {
            Some(token) => rquickjs::String::from_str(ctx, token).map(Some),
            None => Ok(None),
        }
    }

    // https://dom.spec.whatwg.org/#dom-domtokenlist-contains
    fn contains(&self, ctx: Ctx<'js>, token: rquickjs::String<'js>) -> Result<bool> {
        // https://dom.spec.whatwg.org/#dom-domtokenlist-contains
        let token = token.to_string()?;
        Ok(token_list_tokens(&ctx, self.live_element(&ctx)?, &self.attribute)?.contains(&token))
    }

    // https://dom.spec.whatwg.org/#dom-domtokenlist-add
    fn add(&self, ctx: Ctx<'js>, tokens: Vec<rquickjs::String<'js>>) -> Result<()> {
        let tokens = tokens
            .iter()
            .map(rquickjs::String::to_string)
            .collect::<Result<Vec<_>>>()?;
        for token in &tokens {
            validate_token(&ctx, token)?;
        }
        let mut current = token_list_tokens(&ctx, self.live_element(&ctx)?, &self.attribute)?;
        for token in tokens {
            if !current.contains(&token) {
                current.push(token);
            }
        }
        // https://dom.spec.whatwg.org/#dom-domtokenlist-add
        write_token_list(&ctx, self.live_element(&ctx)?, &self.attribute, &current)
    }

    // https://dom.spec.whatwg.org/#dom-domtokenlist-remove
    fn remove(&self, ctx: Ctx<'js>, tokens: Vec<rquickjs::String<'js>>) -> Result<()> {
        let tokens = tokens
            .iter()
            .map(rquickjs::String::to_string)
            .collect::<Result<Vec<_>>>()?;
        for token in &tokens {
            validate_token(&ctx, token)?;
        }
        let mut current = token_list_tokens(&ctx, self.live_element(&ctx)?, &self.attribute)?;
        for token in tokens {
            current.retain(|existing| existing != &token);
        }
        write_token_list(&ctx, self.live_element(&ctx)?, &self.attribute, &current)
    }

    // https://dom.spec.whatwg.org/#dom-domtokenlist-toggle
    fn toggle(
        &self,
        ctx: Ctx<'js>,
        token: rquickjs::String<'js>,
        force: Option<bool>,
    ) -> Result<bool> {
        let token = token.to_string()?;
        validate_token(&ctx, &token)?;
        let mut current = token_list_tokens(&ctx, self.live_element(&ctx)?, &self.attribute)?;
        let present = current.contains(&token);
        let should_be_present = force.unwrap_or(!present);
        if should_be_present != present {
            if should_be_present {
                current.push(token);
            } else {
                current.retain(|existing| existing != &token);
            }
            write_token_list(&ctx, self.live_element(&ctx)?, &self.attribute, &current)?;
        }
        Ok(should_be_present)
    }

    // https://dom.spec.whatwg.org/#dom-domtokenlist-replace
    fn replace(
        &self,
        ctx: Ctx<'js>,
        old: rquickjs::String<'js>,
        new: rquickjs::String<'js>,
    ) -> Result<bool> {
        let old = old.to_string()?;
        let new = new.to_string()?;
        validate_token_pair(&ctx, &old, &new)?;
        let mut current = token_list_tokens(&ctx, self.live_element(&ctx)?, &self.attribute)?;
        if !current.contains(&old) {
            return Ok(false);
        }
        for token in &mut current {
            if token == &old {
                token.clone_from(&new);
            }
        }
        // https://github.com/whatwg/dom/issues/443
        let mut deduped: Vec<String> = Vec::with_capacity(current.len());
        for token in current {
            if !deduped.contains(&token) {
                deduped.push(token);
            }
        }
        write_token_list(&ctx, self.live_element(&ctx)?, &self.attribute, &deduped)?;
        Ok(true)
    }

    // https://dom.spec.whatwg.org/#dom-domtokenlist-supports
    fn supports(&self, ctx: Ctx<'js>, token: rquickjs::String<'js>) -> Result<bool> {
        let token = token.to_string()?;
        match self.attribute.as_ref() {
            // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#attr-iframe-sandbox
            "sandbox" => Ok(crate::protocol::SandboxFlags::supports(&token)),
            // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#blocking-attributes
            "blocking" => Ok(token == "render"),
            // https://dom.spec.whatwg.org/#concept-domtokenlist-validation
            _ => Err(Exception::throw_type(
                &ctx,
                "DOMTokenList has no supported tokens",
            )),
        }
    }
}

fn token_list_tokens(ctx: &Ctx<'_>, id: NodeId, attribute: &LocalName) -> Result<Vec<String>> {
    let world = world(ctx)?;
    let mut tokens: Vec<String> = Vec::new();
    for token in world
        .borrow()
        .document(id)
        .and_then(|parsed| {
            crate::dom::tree::attr(&parsed.document.base, id.node, attribute.as_ref())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default()
        .split_ascii_whitespace()
    {
        if !tokens.iter().any(|existing| existing == token) {
            tokens.push(token.to_string());
        }
    }
    Ok(tokens)
}

// https://dom.spec.whatwg.org/#validate-a-token
fn validate_token(ctx: &Ctx<'_>, token: &str) -> Result<()> {
    if token.is_empty() {
        return Err(throw_dom(ctx, "SyntaxError", "token is empty"));
    }
    if token
        .chars()
        .any(|c| matches!(c, '\t' | '\n' | '\u{c}' | '\r' | ' '))
    {
        return Err(throw_dom(
            ctx,
            "InvalidCharacterError",
            "token contains ASCII whitespace",
        ));
    }
    Ok(())
}

// https://dom.spec.whatwg.org/#dom-domtokenlist-replace
fn validate_token_pair(ctx: &Ctx<'_>, old: &str, new: &str) -> Result<()> {
    if old.is_empty() || new.is_empty() {
        return Err(throw_dom(ctx, "SyntaxError", "token is empty"));
    }
    if old
        .chars()
        .chain(new.chars())
        .any(|c| matches!(c, '\t' | '\n' | '\u{c}' | '\r' | ' '))
    {
        return Err(throw_dom(
            ctx,
            "InvalidCharacterError",
            "token contains ASCII whitespace",
        ));
    }
    Ok(())
}

// https://dom.spec.whatwg.org/#concept-dtl-update
fn write_token_list(
    ctx: &Ctx<'_>,
    id: NodeId,
    attribute: &LocalName,
    tokens: &[String],
) -> Result<()> {
    if tokens.is_empty()
        && world(ctx)?.borrow().document(id).is_none_or(|parsed| {
            crate::dom::tree::attr(&parsed.document.base, id.node, attribute.as_ref()).is_none()
        })
    {
        return Ok(());
    }
    write_tokens(ctx, id, attribute, &tokens.join(" "))
}

fn write_tokens(ctx: &Ctx<'_>, id: NodeId, attribute: &LocalName, value: &str) -> Result<()> {
    set_attribute_sync(ctx, id, attribute.as_ref(), value)
}

// https://dom.spec.whatwg.org/#interface-attr
#[derive(Trace, rquickjs::JsLifetime)]
pub struct JsAttr<'js> {
    pub(crate) id: u64,
    pub(crate) scope: Handle,
    child_nodes: AttrChildren<'js>,
}

#[derive(rquickjs::JsLifetime)]
struct AttrChildren<'js>(RefCell<Option<Value<'js>>>);

impl<'js> Trace<'js> for AttrChildren<'js> {
    fn trace<'a>(&self, tracer: rquickjs::class::Tracer<'a, 'js>) {
        self.0.borrow().trace(tracer);
    }
}

include!(concat!(env!("OUT_DIR"), "/Attr.rs"));

pub(super) type AttrArgument<'js> = Class<'js, JsAttr<'js>>;

// https://dom.spec.whatwg.org/#interface-attr
impl<'js> event_target_generated::EventTarget<'js> for JsAttr<'js> {
    fn constructor(ctx: &Ctx<'js>) -> Result<Self> {
        Err(rquickjs::Exception::throw_type(ctx, "Illegal constructor"))
    }

    // https://dom.spec.whatwg.org/#dom-eventtarget-addeventlistener
    fn add_event_listener(
        &self,
        ctx: Ctx<'js>,
        _this: Object<'js>,
        typ: rquickjs::String<'js>,
        callback: Value<'js>,
        options: event_target_generated::AddEventListenerOptionsOrBoolean,
    ) -> Result<()> {
        let state = attr_state(&ctx, self.scope.0, self.id)?;
        let home = attr_context(&ctx, self.scope.0, self.id)?;
        let callback = listener_callback(&home, callback)?;
        let options = listener_options(options);
        add_listener_parsed(
            &home,
            EventTargetKey::Attribute {
                scope: state.scope,
                id: self.id,
            },
            typ.to_string()?,
            callback,
            options,
        )
    }

    // https://dom.spec.whatwg.org/#dom-eventtarget-removeeventlistener
    fn remove_event_listener(
        &self,
        ctx: Ctx<'js>,
        _this: Object<'js>,
        typ: rquickjs::String<'js>,
        callback: Value<'js>,
        options: event_target_generated::BooleanOrEventListenerOptions,
    ) -> Result<()> {
        let state = attr_state(&ctx, self.scope.0, self.id)?;
        let home = attr_context(&ctx, self.scope.0, self.id)?;
        let callback = listener_callback(&home, callback)?;
        let capture = remove_capture(options);
        remove_listener_parsed(
            &home,
            EventTargetKey::Attribute {
                scope: state.scope,
                id: self.id,
            },
            &typ.to_string()?,
            callback.as_ref(),
            capture,
        )
    }

    // https://dom.spec.whatwg.org/#dom-eventtarget-dispatchevent
    fn dispatch_event(&self, ctx: Ctx<'js>, _this: Object<'js>, event: Value<'js>) -> Result<bool> {
        let state = attr_state(&ctx, self.scope.0, self.id)?;
        let home = attr_context(&ctx, self.scope.0, self.id)?;
        let event = Class::<JsEvent>::from_js(&home, event)?;
        dispatch_event(
            &home,
            EventTargetKey::Attribute {
                scope: state.scope,
                id: self.id,
            },
            &event,
        )
    }
}

impl super::host::SharedClass for JsAttr<'_> {
    // https://dom.spec.whatwg.org/#interface-attr
    fn require_interface(&self, ctx: &Ctx<'_>, interface: &str) -> Result<()> {
        if matches!(interface, "Attr" | "Node" | "EventTarget") {
            Ok(())
        } else {
            Err(Exception::throw_type(ctx, "incompatible receiver"))
        }
    }
}

impl<'object> JsAttr<'object> {
    // https://dom.spec.whatwg.org/#dom-node-nodevalue
    pub(super) fn node_value<'js>(&self, ctx: &Ctx<'js>) -> Result<Option<rquickjs::String<'js>>> {
        rquickjs::String::from_str(ctx.clone(), &attr_value(ctx, self.scope.0, self.id)?).map(Some)
    }

    pub(super) fn set_node_value<'js>(
        &self,
        ctx: &Ctx<'js>,
        value: Option<rquickjs::String<'js>>,
    ) -> Result<()> {
        // https://dom.spec.whatwg.org/#dom-node-nodevalue
        set_attr_value(
            ctx,
            self.scope.0,
            self.id,
            value
                .map(|value| value.to_string())
                .transpose()?
                .unwrap_or_default(),
        )
    }

    // https://dom.spec.whatwg.org/#dom-node-textcontent
    pub(super) fn text_content<'js>(
        &self,
        ctx: &Ctx<'js>,
    ) -> Result<Option<rquickjs::String<'js>>> {
        self.node_value(ctx)
    }

    pub(super) fn set_text_content<'js>(
        &self,
        ctx: &Ctx<'js>,
        value: Option<rquickjs::String<'js>>,
    ) -> Result<()> {
        self.set_node_value(ctx, value)
    }

    pub(super) fn node_name(&self, ctx: &Ctx<'_>) -> Result<String> {
        Ok(attr_state(ctx, self.scope.0, self.id)?.qualified)
    }

    pub(super) fn owner_document<'js>(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        // https://dom.spec.whatwg.org/#concept-node-document
        let home = attr_context(ctx, self.scope.0, self.id)?;
        wrap_node(&home, attr_state(&home, self.scope.0, self.id)?.document)
    }

    // https://dom.spec.whatwg.org/#dom-node-baseuri
    pub(super) fn base_uri(&self, ctx: &Ctx<'_>) -> Result<crate::dom_string::DomString> {
        let home = attr_context(ctx, self.scope.0, self.id)?;
        let document = attr_state(&home, self.scope.0, self.id)?.document;
        Ok(super::document_base_url_string(&home, document).into())
    }

    // https://dom.spec.whatwg.org/#dom-node-childnodes
    pub(super) fn child_nodes(&self, ctx: &Ctx<'object>) -> Result<Value<'object>> {
        if let Some(saved) = self.child_nodes.0.borrow().clone() {
            return Ok(saved);
        }
        let home = attr_context(ctx, self.scope.0, self.id)?;
        let list = super::live_collection(
            &home,
            self.scope.0,
            super::CollectionKind::Static(Vec::new()),
            None,
        )?;
        *self.child_nodes.0.borrow_mut() = Some(list.clone());
        Ok(list)
    }

    // https://dom.spec.whatwg.org/#dom-node-getrootnode
    pub(super) fn get_root_node<'js>(
        &self,
        ctx: Ctx<'js>,
        _options: super::node::core::node_generated::GetRootNodeOptions,
    ) -> Result<Value<'js>> {
        attr_wrapper(&ctx, self.id)
    }

    // https://dom.spec.whatwg.org/#dom-node-clonenode
    pub(super) fn clone_node<'js>(&self, ctx: Ctx<'js>, _deep: bool) -> Result<Value<'js>> {
        let state = attr_state(&ctx, self.scope.0, self.id)?;
        let clone = new_detached_attr(
            &ctx,
            state.document,
            state.namespace,
            state.prefix,
            state.local,
            state.qualified,
        )?;
        set_attr_value(
            &ctx,
            state.document,
            clone,
            attr_value(&ctx, self.scope.0, self.id)?,
        )?;
        attr_wrapper(&ctx, clone)
    }

    // https://dom.spec.whatwg.org/#dom-node-issamenode
    pub(super) fn is_same_node(&self, other: Option<super::host::NodeReference>) -> bool {
        other
            == Some(super::host::NodeReference::Attribute {
                scope: self.scope.0,
                id: self.id,
            })
    }

    // https://dom.spec.whatwg.org/#concept-node-equals
    pub(super) fn is_equal_node(
        &self,
        ctx: Ctx<'_>,
        other: Option<super::host::NodeReference>,
    ) -> Result<bool> {
        let Some(super::host::NodeReference::Attribute { scope, id }) = other else {
            return Ok(false);
        };
        let a = attr_state(&ctx, self.scope.0, self.id)?;
        let b = attr_state(&ctx, scope, id)?;
        Ok(a.namespace == b.namespace
            && a.local == b.local
            && attr_value(&ctx, self.scope.0, self.id)? == attr_value(&ctx, scope, id)?)
    }

    // https://dom.spec.whatwg.org/#dom-node-contains
    pub(super) fn contains(&self, other: Option<super::host::NodeReference>) -> bool {
        self.is_same_node(other)
    }

    pub(super) fn compare_document_position(
        &self,
        ctx: Ctx<'_>,
        other: super::host::NodeReference,
    ) -> Result<u16> {
        super::compare_node_position(
            &ctx,
            super::host::NodeReference::Attribute {
                scope: self.scope.0,
                id: self.id,
            },
            other,
        )
    }

    // https://dom.spec.whatwg.org/#concept-node-ensure-pre-insert-validity
    #[expect(
        clippy::unused_self,
        reason = "the Node dispatch shape requires the method; the operation ignores the wrapper"
    )]
    pub(super) fn append_child<'js>(
        &self,
        ctx: Ctx<'js>,
        _node: super::host::NodeReference,
    ) -> Result<Value<'js>> {
        Err(throw_dom(
            &ctx,
            "HierarchyRequestError",
            "attributes cannot have children",
        ))
    }
    pub(super) fn insert_before<'js>(
        &self,
        ctx: Ctx<'js>,
        node: super::host::NodeReference,
        _child: Option<super::host::NodeReference>,
    ) -> Result<Value<'js>> {
        self.append_child(ctx, node)
    }
    // https://dom.spec.whatwg.org/#concept-node-pre-remove
    #[expect(
        clippy::unused_self,
        reason = "the Node dispatch shape requires the method; the operation ignores the wrapper"
    )]
    pub(super) fn remove_child<'js>(
        &self,
        ctx: Ctx<'js>,
        _child: super::host::NodeReference,
    ) -> Result<Value<'js>> {
        Err(throw_dom(
            &ctx,
            "NotFoundError",
            "attributes have no children",
        ))
    }
    // https://dom.spec.whatwg.org/#concept-node-replace
    pub(super) fn replace_child<'js>(
        &self,
        ctx: Ctx<'js>,
        node: super::host::NodeReference,
        _child: super::host::NodeReference,
    ) -> Result<Value<'js>> {
        self.append_child(ctx, node)
    }

    // https://dom.spec.whatwg.org/#locate-a-namespace
    pub(super) fn lookup_namespace_uri<'js>(
        &self,
        ctx: Ctx<'js>,
        prefix: Option<rquickjs::String<'js>>,
    ) -> Result<Value<'js>> {
        let prefix = prefix
            .map(|value| value.to_string())
            .transpose()?
            .filter(|value| !value.is_empty());
        let Some(owner) = attr_owner(&ctx, self.scope.0, self.id) else {
            return Ok(Value::new_null(ctx));
        };
        let world = world_for_node(&ctx, owner)?;
        let world = world.borrow();
        let found = world.document(owner).and_then(|parsed| {
            crate::dom::namespaces::locate_namespace(&parsed.document, owner, prefix.as_deref())
        });
        match found {
            Some(namespace) => string_value(&ctx, &namespace),
            None => Ok(Value::new_null(ctx)),
        }
    }
    // https://dom.spec.whatwg.org/#dom-node-lookupprefix
    pub(super) fn lookup_prefix<'js>(
        &self,
        ctx: Ctx<'js>,
        namespace: Option<rquickjs::String<'js>>,
    ) -> Result<Value<'js>> {
        let namespace = namespace
            .map(|value| value.to_string())
            .transpose()?
            .filter(|value| !value.is_empty());
        let (Some(owner), Some(namespace)) = (attr_owner(&ctx, self.scope.0, self.id), namespace)
        else {
            return Ok(Value::new_null(ctx));
        };
        let world = world_for_node(&ctx, owner)?;
        let world = world.borrow();
        let found = world.document(owner).and_then(|parsed| {
            crate::dom::namespaces::locate_prefix(&parsed.document, owner, &namespace)
        });
        match found {
            Some(prefix) => string_value(&ctx, &prefix),
            None => Ok(Value::new_null(ctx)),
        }
    }
    // https://dom.spec.whatwg.org/#dom-node-isdefaultnamespace
    pub(super) fn is_default_namespace<'js>(
        &self,
        ctx: Ctx<'js>,
        namespace: Option<rquickjs::String<'js>>,
    ) -> Result<bool> {
        let namespace = namespace
            .map(|value| value.to_string())
            .transpose()?
            .filter(|value| !value.is_empty());
        let found = self.lookup_namespace_uri(ctx.clone(), None)?;
        let found = if found.is_null() {
            None
        } else {
            Some(rquickjs::String::from_js(&ctx, found)?.to_string()?)
        };
        Ok(found == namespace)
    }
}

// https://dom.spec.whatwg.org/#interface-attr
impl<'js> node_generated::Node<'js> for JsAttr<'js> {
    // https://dom.spec.whatwg.org/#dom-node-nodetype
    fn get_node_type(&self, _ctx: &Ctx<'js>) -> Result<u16> {
        Ok(2)
    }

    // https://dom.spec.whatwg.org/#dom-node-nodename
    fn get_node_name(&self, ctx: &Ctx<'js>) -> Result<rquickjs::String<'js>> {
        let name = self.node_name(ctx)?;
        rquickjs::String::from_str(ctx.clone(), &name)
    }

    // https://dom.spec.whatwg.org/#dom-node-baseuri
    fn get_base_uri(&self, ctx: &Ctx<'js>) -> Result<crate::dom_string::DomString> {
        self.base_uri(ctx)
    }

    // https://dom.spec.whatwg.org/#dom-node-isconnected
    fn get_is_connected(&self, _ctx: &Ctx<'js>) -> Result<bool> {
        Ok(false)
    }

    // https://dom.spec.whatwg.org/#dom-node-ownerdocument
    fn get_owner_document(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        self.owner_document(ctx)
    }

    // https://dom.spec.whatwg.org/#dom-node-getrootnode
    fn get_root_node(
        &self,
        ctx: Ctx<'js>,
        arg_0: node_generated::GetRootNodeOptions,
    ) -> Result<Value<'js>> {
        self.get_root_node(ctx, arg_0)
    }

    // https://dom.spec.whatwg.org/#dom-node-parentnode
    fn get_parent_node(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        Ok(Value::new_null(ctx.clone()))
    }

    // https://dom.spec.whatwg.org/#dom-node-parentelement
    fn get_parent_element(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        Ok(Value::new_null(ctx.clone()))
    }

    // https://dom.spec.whatwg.org/#dom-node-haschildnodes
    fn has_child_nodes(&self, _ctx: Ctx<'js>) -> Result<bool> {
        Ok(false)
    }

    // https://dom.spec.whatwg.org/#dom-node-childnodes
    fn get_child_nodes(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        self.child_nodes(ctx)
    }

    // https://dom.spec.whatwg.org/#dom-node-firstchild
    fn get_first_child(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        Ok(Value::new_null(ctx.clone()))
    }

    // https://dom.spec.whatwg.org/#dom-node-lastchild
    fn get_last_child(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        Ok(Value::new_null(ctx.clone()))
    }

    // https://dom.spec.whatwg.org/#dom-node-previoussibling
    fn get_previous_sibling(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        Ok(Value::new_null(ctx.clone()))
    }

    // https://dom.spec.whatwg.org/#dom-node-nextsibling
    fn get_next_sibling(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        Ok(Value::new_null(ctx.clone()))
    }

    // https://dom.spec.whatwg.org/#dom-node-nodevalue
    fn get_node_value(&self, ctx: &Ctx<'js>) -> Result<Option<rquickjs::String<'js>>> {
        self.node_value(ctx)
    }

    // https://dom.spec.whatwg.org/#dom-node-nodevalue
    fn set_node_value(&self, ctx: &Ctx<'js>, value: Option<rquickjs::String<'js>>) -> Result<()> {
        self.set_node_value(ctx, value)
    }

    // https://dom.spec.whatwg.org/#dom-node-textcontent
    fn get_text_content(&self, ctx: &Ctx<'js>) -> Result<Option<rquickjs::String<'js>>> {
        self.text_content(ctx)
    }

    // https://dom.spec.whatwg.org/#dom-node-textcontent
    fn set_text_content(&self, ctx: &Ctx<'js>, value: Option<rquickjs::String<'js>>) -> Result<()> {
        self.set_text_content(ctx, value)
    }

    // https://dom.spec.whatwg.org/#dom-node-normalize
    fn normalize(&self, _ctx: Ctx<'js>) -> Result<()> {
        Ok(())
    }

    // https://dom.spec.whatwg.org/#dom-node-clonenode
    fn clone_node(&self, ctx: Ctx<'js>, arg_0: bool) -> Result<Value<'js>> {
        self.clone_node(ctx, arg_0)
    }

    // https://dom.spec.whatwg.org/#dom-node-isequalnode
    fn is_equal_node(
        &self,
        ctx: Ctx<'js>,
        arg_0: Option<super::host::NodeReference>,
    ) -> Result<bool> {
        self.is_equal_node(ctx, arg_0)
    }

    // https://dom.spec.whatwg.org/#dom-node-issamenode
    fn is_same_node(
        &self,
        _ctx: Ctx<'js>,
        arg_0: Option<super::host::NodeReference>,
    ) -> Result<bool> {
        Ok(self.is_same_node(arg_0))
    }

    // https://dom.spec.whatwg.org/#dom-node-comparedocumentposition
    fn compare_document_position(
        &self,
        ctx: Ctx<'js>,
        arg_0: super::host::NodeReference,
    ) -> Result<u16> {
        self.compare_document_position(ctx, arg_0)
    }

    // https://dom.spec.whatwg.org/#dom-node-contains
    fn contains(&self, _ctx: Ctx<'js>, arg_0: Option<super::host::NodeReference>) -> Result<bool> {
        Ok(self.contains(arg_0))
    }

    // https://dom.spec.whatwg.org/#dom-node-lookupprefix
    fn lookup_prefix(
        &self,
        ctx: Ctx<'js>,
        arg_0: Option<rquickjs::String<'js>>,
    ) -> Result<Option<rquickjs::String<'js>>> {
        let value = self.lookup_prefix(ctx.clone(), arg_0)?;
        if value.is_null() || value.is_undefined() {
            Ok(None)
        } else {
            rquickjs::FromJs::from_js(&ctx, value).map(Some)
        }
    }

    // https://dom.spec.whatwg.org/#dom-node-lookupnamespaceuri
    fn lookup_namespace_uri(
        &self,
        ctx: Ctx<'js>,
        arg_0: Option<rquickjs::String<'js>>,
    ) -> Result<Option<rquickjs::String<'js>>> {
        let value = self.lookup_namespace_uri(ctx.clone(), arg_0)?;
        if value.is_null() || value.is_undefined() {
            Ok(None)
        } else {
            rquickjs::FromJs::from_js(&ctx, value).map(Some)
        }
    }

    // https://dom.spec.whatwg.org/#dom-node-isdefaultnamespace
    fn is_default_namespace(
        &self,
        ctx: Ctx<'js>,
        arg_0: Option<rquickjs::String<'js>>,
    ) -> Result<bool> {
        self.is_default_namespace(ctx, arg_0)
    }

    // https://dom.spec.whatwg.org/#dom-node-insertbefore
    fn insert_before(
        &self,
        ctx: Ctx<'js>,
        arg_0: super::host::NodeReference,
        arg_1: Option<super::host::NodeReference>,
    ) -> Result<Value<'js>> {
        self.insert_before(ctx, arg_0, arg_1)
    }

    // https://dom.spec.whatwg.org/#dom-node-appendchild
    fn append_child(&self, ctx: Ctx<'js>, arg_0: super::host::NodeReference) -> Result<Value<'js>> {
        self.append_child(ctx, arg_0)
    }

    // https://dom.spec.whatwg.org/#dom-node-replacechild
    fn replace_child(
        &self,
        ctx: Ctx<'js>,
        arg_0: super::host::NodeReference,
        arg_1: super::host::NodeReference,
    ) -> Result<Value<'js>> {
        self.replace_child(ctx, arg_0, arg_1)
    }

    // https://dom.spec.whatwg.org/#dom-node-removechild
    fn remove_child(&self, ctx: Ctx<'js>, arg_0: super::host::NodeReference) -> Result<Value<'js>> {
        self.remove_child(ctx, arg_0)
    }
}

impl<'js> attr_generated::Attr<'js> for JsAttr<'js> {
    // https://dom.spec.whatwg.org/#dom-attr-name
    fn get_name(&self, ctx: &Ctx<'js>) -> Result<rquickjs::String<'js>> {
        rquickjs::String::from_str(
            ctx.clone(),
            &attr_state(ctx, self.scope.0, self.id)?.qualified,
        )
    }

    // https://dom.spec.whatwg.org/#dom-attr-localname
    fn get_local_name(&self, ctx: &Ctx<'js>) -> Result<rquickjs::String<'js>> {
        rquickjs::String::from_str(ctx.clone(), &attr_state(ctx, self.scope.0, self.id)?.local)
    }

    // https://dom.spec.whatwg.org/#dom-attr-prefix
    fn get_prefix(&self, ctx: &Ctx<'js>) -> Result<Option<rquickjs::String<'js>>> {
        attr_state(ctx, self.scope.0, self.id)?
            .prefix
            .map(|prefix| rquickjs::String::from_str(ctx.clone(), &prefix))
            .transpose()
    }

    // https://dom.spec.whatwg.org/#dom-attr-namespaceuri
    fn get_namespace_uri(&self, ctx: &Ctx<'js>) -> Result<Option<rquickjs::String<'js>>> {
        let namespace = attr_state(ctx, self.scope.0, self.id)?.namespace;
        if namespace.is_empty() {
            Ok(None)
        } else {
            rquickjs::String::from_str(ctx.clone(), &namespace).map(Some)
        }
    }

    // https://dom.spec.whatwg.org/#dom-attr-value
    fn get_value(&self, ctx: &Ctx<'js>) -> Result<rquickjs::String<'js>> {
        rquickjs::String::from_str(ctx.clone(), &attr_value(ctx, self.scope.0, self.id)?)
    }

    // https://dom.spec.whatwg.org/#dom-attr-value
    fn set_value(&self, ctx: &Ctx<'js>, value: rquickjs::String<'js>) -> Result<()> {
        set_attr_value(ctx, self.scope.0, self.id, value.to_string()?)
    }

    // https://dom.spec.whatwg.org/#dom-attr-ownerelement
    fn get_owner_element(&self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
        let home = attr_context(ctx, self.scope.0, self.id)?;
        child_value(&home, attr_owner(&home, self.scope.0, self.id))
    }

    // https://dom.spec.whatwg.org/#dom-attr-specified
    fn get_specified(&self, _ctx: &Ctx<'js>) -> Result<bool> {
        Ok(true)
    }
}

impl<'js> named_node_map_generated::NamedNodeMap<'js> for JsNamedNodeMap {
    // https://dom.spec.whatwg.org/#dom-namednodemap-length
    fn get_length(&self, ctx: &Ctx<'js>) -> Result<usize> {
        self.length(ctx)
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-item
    fn item(&self, ctx: Ctx<'js>, arg_0: u32) -> Result<Value<'js>> {
        self.item(ctx, arg_0)
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-getnameditem
    fn get_named_item(&self, ctx: Ctx<'js>, arg_0: rquickjs::String<'js>) -> Result<Value<'js>> {
        self.get_named_item(ctx, arg_0)
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-getnameditemns
    fn get_named_item_ns(
        &self,
        ctx: Ctx<'js>,
        arg_0: Option<rquickjs::String<'js>>,
        arg_1: rquickjs::String<'js>,
    ) -> Result<Value<'js>> {
        self.get_named_item_ns(
            ctx,
            OptString(arg_0.map(|name| name.to_string()).transpose()?),
            WebIdlString(arg_1.to_string()?),
        )
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-setnameditem
    fn set_named_item(&self, ctx: Ctx<'js>, arg_0: Value<'js>) -> Result<Value<'js>> {
        let attr = AttrArgument::from_value(&arg_0)?;
        self.set_named_item(ctx, attr)
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-setnameditemns
    fn set_named_item_ns(&self, ctx: Ctx<'js>, arg_0: Value<'js>) -> Result<Value<'js>> {
        let attr = AttrArgument::from_value(&arg_0)?;
        self.set_named_item_ns(ctx, attr)
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-removenameditem
    fn remove_named_item(&self, ctx: Ctx<'js>, arg_0: rquickjs::String<'js>) -> Result<Value<'js>> {
        self.remove_named_item(ctx, WebIdlString(arg_0.to_string()?))
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-removenameditemns
    fn remove_named_item_ns(
        &self,
        ctx: Ctx<'js>,
        arg_0: Option<rquickjs::String<'js>>,
        arg_1: rquickjs::String<'js>,
    ) -> Result<Value<'js>> {
        self.remove_named_item_ns(
            ctx,
            OptString(arg_0.map(|name| name.to_string()).transpose()?),
            WebIdlString(arg_1.to_string()?),
        )
    }

    // https://dom.spec.whatwg.org/#interface-namednodemap
    fn supported_names(&self, ctx: &Ctx<'js>) -> Result<Vec<String>> {
        let element = self.live_element(ctx)?;
        let html = with_node_data(ctx, element, |data| {
            data.and_then(|data| data.downcast_element())
                .is_some_and(|element| element.name.ns == crate::dom::tree::html_namespace())
        })
        .unwrap_or(false)
            && super::document::document_is_html_content(ctx, element);
        let world_rc = world_for_node(ctx, element)?;
        let world = world_rc.borrow();
        let mut seen = HashSet::new();
        Ok(world
            .document(element)
            .map_or_default(|parsed| {
                let base = &parsed.document.base;
                base.get_node(element.node)
                    .and_then(|node| node.data.downcast_element())
                    .map_or_default(|element| {
                        element
                            .attrs
                            .iter()
                            .map(|attribute| qualified_name(&attribute.name))
                            .collect::<Vec<_>>()
                    })
            })
            .into_iter()
            .filter(|name| !html || !name.bytes().any(|byte| byte.is_ascii_uppercase()))
            .filter(|name| seen.insert(name.clone()))
            .collect())
    }
}

// https://dom.spec.whatwg.org/#interface-namednodemap
#[derive(Trace, rquickjs::JsLifetime)]
pub struct JsNamedNodeMap {
    pub(crate) element: Handle,
}

include!(concat!(env!("OUT_DIR"), "/NamedNodeMap.rs"));

impl JsNamedNodeMap {
    // https://dom.spec.whatwg.org/#concept-node-adopt
    fn live_element(&self, ctx: &Ctx<'_>) -> Result<NodeId> {
        Ok(world(ctx)?
            .borrow_mut()
            .registry()
            .borrow_mut()
            .live_node_id(self.element.0))
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-length
    fn length(&self, ctx: &Ctx<'_>) -> Result<usize> {
        let element = self.live_element(ctx)?;
        let world = world(ctx)?;
        let parsed = world.borrow();
        let Some(parsed) = parsed.document(element) else {
            return Ok(0);
        };
        Ok(parsed
            .document
            .base
            .get_node(element.node)
            .and_then(|node| node.data.downcast_element())
            .map_or(0, |element| element.attrs.len()))
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-item
    fn item<'js>(&self, ctx: Ctx<'js>, index: u32) -> Result<Value<'js>> {
        let element = self.live_element(&ctx)?;
        let Some(attribute) = attribute_at(&ctx, element, i64::from(index))? else {
            return Ok(Value::new_null(ctx));
        };
        match attached_attr_id(&ctx, element, &attribute.0, &attribute.1)? {
            Some(id) => attr_wrapper(&ctx, id),
            None => Ok(Value::new_null(ctx)),
        }
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-getnameditem
    fn get_named_item<'js>(
        &self,
        ctx: Ctx<'js>,
        name: rquickjs::String<'js>,
    ) -> Result<Value<'js>> {
        named_item(&ctx, self.live_element(&ctx)?, &name.to_string()?)
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-getnameditemns
    fn get_named_item_ns<'js>(
        &self,
        ctx: Ctx<'js>,
        namespace: OptString,
        local: WebIdlString,
    ) -> Result<Value<'js>> {
        let element = self.live_element(&ctx)?;
        let namespace = namespace.0.unwrap_or_default();
        match attached_attr_id(&ctx, element, &namespace, &local.0)? {
            Some(id) => attr_wrapper(&ctx, id),
            None => Ok(Value::new_null(ctx)),
        }
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-setnameditem
    fn set_named_item<'js>(&self, ctx: Ctx<'js>, attr: AttrArgument<'js>) -> Result<Value<'js>> {
        set_attribute_node(&ctx, self.live_element(&ctx)?, &attr.into_value())
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-setnameditemns
    fn set_named_item_ns<'js>(&self, ctx: Ctx<'js>, attr: AttrArgument<'js>) -> Result<Value<'js>> {
        set_attribute_node(&ctx, self.live_element(&ctx)?, &attr.into_value())
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-removenameditem
    fn remove_named_item<'js>(&self, ctx: Ctx<'js>, name: WebIdlString) -> Result<Value<'js>> {
        let element = self.live_element(&ctx)?;
        let world_rc = world(&ctx)?;
        let Some((namespace, local, id)) = named_attribute_id(&ctx, &world_rc, element, &name.0)?
        else {
            return Err(throw_dom(&ctx, "NotFoundError", "no such attribute"));
        };
        let value = attr_wrapper(&ctx, id)?;
        remove_attribute_sync(&ctx, element, &namespace, &local, true)?;
        Ok(value)
    }

    // https://dom.spec.whatwg.org/#dom-namednodemap-removenameditemns
    fn remove_named_item_ns<'js>(
        &self,
        ctx: Ctx<'js>,
        namespace: OptString,
        local: WebIdlString,
    ) -> Result<Value<'js>> {
        let element = self.live_element(&ctx)?;
        let namespace = namespace.0.unwrap_or_default();
        let value = match attached_attr_id(&ctx, element, &namespace, &local.0)? {
            Some(id) => attr_wrapper(&ctx, id)?,
            None => return Err(throw_dom(&ctx, "NotFoundError", "no such attribute")),
        };
        remove_attribute_sync(&ctx, element, &namespace, &local.0, true)?;
        Ok(value)
    }
}

fn attribute_at(ctx: &Ctx<'_>, element: NodeId, index: i64) -> Result<Option<(String, String)>> {
    let world_rc = world_for_node(ctx, element)?;
    let world = world_rc.borrow();
    let Some(parsed) = world.document(element) else {
        return Ok(None);
    };
    let base = &parsed.document.base;
    let Some(data) = base
        .get_node(element.node)
        .and_then(|node| node.data.downcast_element())
    else {
        return Ok(None);
    };
    Ok(usize::try_from(index)
        .ok()
        .and_then(|index| data.attrs.as_slice().get(index))
        .map(|attribute| {
            (
                attribute.name.ns.to_string(),
                attribute.name.local.to_string(),
            )
        }))
}

fn named_item<'js>(ctx: &Ctx<'js>, element: NodeId, name: &str) -> Result<Value<'js>> {
    let world_rc = world_for_node(ctx, element)?;
    match named_attribute_id(ctx, &world_rc, element, name)? {
        Some((_, _, id)) => attr_wrapper(ctx, id),
        None => Ok(Value::new_null(ctx.clone())),
    }
}

// https://dom.spec.whatwg.org/#concept-element-attributes-get-by-name
pub(super) fn attribute_local_name(ctx: &Ctx<'_>, element: NodeId, name: &str) -> String {
    let html = with_node_data(ctx, element, |data| {
        data.and_then(|data| data.downcast_element())
            .is_some_and(|element| element.name.ns == crate::dom::tree::html_namespace())
    })
    .unwrap_or(false)
        && super::document::document_is_html_content(ctx, element);
    if html {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    }
}

fn named_attribute_id(
    ctx: &Ctx<'_>,
    world_rc: &Rc<RefCell<World>>,
    element: NodeId,
    name: &str,
) -> Result<Option<(String, String, u64)>> {
    let name = attribute_local_name(ctx, element, name);
    let found = {
        let world = world_rc.borrow();
        let Some(parsed) = world.document(element) else {
            return Ok(None);
        };
        parsed
            .document
            .base
            .get_node(element.node)
            .and_then(|node| node.data.downcast_element())
            .and_then(|element| {
                element
                    .attrs
                    .iter()
                    .find(|attribute| qualified_name_eq(&attribute.name, &name))
                    .map(|attribute| {
                        (
                            attribute.name.ns.to_string(),
                            attribute.name.local.to_string(),
                        )
                    })
            })
    };
    let Some((namespace, local)) = found else {
        return Ok(None);
    };
    Ok(attached_attr_id(ctx, element, &namespace, &local)?.map(|id| (namespace, local, id)))
}

pub(crate) fn attr_state(ctx: &Ctx<'_>, scope: NodeId, id: u64) -> Result<AttrState> {
    let registry = realm_registry(ctx)?;
    registry
        .borrow()
        .attributes
        .state(id)
        .filter(|state| state.scope == scope)
        .cloned()
        .ok_or_else(|| Exception::throw_type(ctx, "stale attribute"))
}

fn attr_context<'js>(ctx: &Ctx<'js>, scope: NodeId, id: u64) -> Result<Ctx<'js>> {
    let state = attr_state(ctx, scope, id)?;
    let owner = world_for_node(ctx, state.document)?;
    let prototype = owner
        .borrow()
        .brand("Attr")
        .ok_or_else(|| Exception::throw_internal(ctx, "missing Attr prototype"))?;
    Ok(prototype.restore(ctx)?.ctx().clone())
}

pub(crate) fn attr_owner(ctx: &Ctx<'_>, scope: NodeId, id: u64) -> Option<NodeId> {
    let state = attr_state(ctx, scope, id).ok()?;
    let owner = state.owner?;
    let world_rc = world_for_node(ctx, owner).ok()?;
    let world = world_rc.borrow();
    let parsed = world.document(owner)?;
    element_attribute(
        &parsed.document.base,
        owner.node,
        &state.namespace,
        &state.local,
    )
    .map(|_| owner)
}

fn attr_value(ctx: &Ctx<'_>, scope: NodeId, id: u64) -> Result<String> {
    let state = attr_state(ctx, scope, id)?;
    if let Some(owner) = attr_owner(ctx, scope, id) {
        let world_rc = world_for_node(ctx, owner)?;
        let world = world_rc.borrow();
        if let Some(parsed) = world.document(owner)
            && let Some(value) = attribute_ns_value(
                &parsed.document.base,
                owner.node,
                &state.namespace,
                &state.local,
            )
        {
            return Ok(value);
        }
    }
    Ok(state.value)
}

fn set_attr_value(ctx: &Ctx<'_>, scope: NodeId, id: u64, value: String) -> Result<()> {
    let home = attr_context(ctx, scope, id)?;
    let snapshot = attr_state(ctx, scope, id)?;
    let world_rc = match snapshot.owner {
        Some(owner) => world_for_node(&home, owner)?,
        None => world(&home)?,
    };
    if let Some(owner) = snapshot.owner {
        let name = QualName::new(
            snapshot.prefix.as_deref().map(markup5ever::Prefix::from),
            markup5ever::Namespace::from(snapshot.namespace.clone()),
            LocalName::from(snapshot.local.clone()),
        );
        let world = world_rc.borrow();
        let old_value = world.document(owner).and_then(|parsed| {
            attribute_ns_value(
                &parsed.document.base,
                owner.node,
                &snapshot.namespace,
                &snapshot.local,
            )
        });
        let Some(mut parsed) = world.document_mut(owner) else {
            return Err(Exception::throw_type(ctx, "stale attribute owner"));
        };
        if parsed.document.base.get_node(owner.node).is_none() {
            return Err(Exception::throw_type(ctx, "stale attribute owner"));
        }
        parsed
            .document
            .base
            .mutate()
            .set_attribute(owner.node, name, &value);
        parsed.document.record(JournalEntry::Attributes {
            target: owner,
            // https://dom.spec.whatwg.org/#handle-attribute-changes
            name: snapshot.local.clone(),
            namespace: snapshot.namespace,
            old_value,
        });
        drop(parsed);
        drop(world);
    }
    let world = world_rc.borrow();
    let registry = world.registry();
    let mut registry = registry.borrow_mut();
    let state = registry
        .attributes
        .state_mut(id)
        .filter(|state| state.scope == scope)
        .ok_or_else(|| Exception::throw_type(ctx, "stale attribute"))?;
    state.value = value;
    drop(registry);
    drop(world);
    schedule_mutation_delivery(&home)
}

pub(crate) fn attached_attr_id(
    ctx: &Ctx<'_>,
    element: NodeId,
    namespace: &str,
    local: &str,
) -> Result<Option<u64>> {
    let world_rc = world_for_node(ctx, element)?;
    let world = world_rc.borrow();
    let info = {
        let Some(parsed) = world.document(element) else {
            return Ok(None);
        };
        element_attribute(&parsed.document.base, element.node, namespace, local)
    };
    let document = world
        .document(element)
        .map(|parsed| NodeId {
            document: element.document,
            node: parsed.document.base.root_node().id,
        })
        .ok_or_else(|| Exception::throw_type(ctx, "stale attribute owner"))?;
    let registry = world.registry();
    drop(world);
    let mut registry = registry.borrow_mut();
    let Some((prefix, qualified, value)) = info else {
        registry.attributes.detach(element, namespace, local);
        return Ok(None);
    };
    if let Some(id) = registry.attributes.attached(element, namespace, local) {
        registry.attributes.touch(element, namespace, local, value);
        return Ok(Some(id));
    }
    let id = registry
        .attributes
        .create(AttrState {
            scope: document,
            document,
            owner: Some(element),
            value,
            namespace: namespace.to_owned(),
            prefix,
            local: local.to_owned(),
            qualified,
        })
        .ok_or_else(|| Exception::throw_internal(ctx, "attribute ids exhausted"))?;
    Ok(Some(id))
}

pub(crate) fn attr_wrapper<'js>(ctx: &Ctx<'js>, id: u64) -> Result<Value<'js>> {
    let registry = realm_registry(ctx)?;
    let state = registry
        .borrow()
        .attributes
        .state(id)
        .cloned()
        .ok_or_else(|| Exception::throw_type(ctx, "stale attribute"))?;
    let home = attr_context(ctx, state.scope, id)?;
    if let Some(saved) = registry.borrow().attributes.wrapper(id)
        && let Some(value) = deref_weak(&home, saved)?
    {
        return Ok(value);
    }
    // https://webidl.spec.whatwg.org/#internally-create-a-new-object-implementing-the-interface
    let owner = world_for_node(&home, state.document)?;
    let proto = owner
        .borrow()
        .brand("Attr")
        .ok_or_else(|| Exception::throw_internal(ctx, "missing Attr prototype"))?;
    let proto = proto.restore(ctx)?;
    let class = super::host::instance_proto(
        JsAttr {
            id,
            scope: Handle(state.scope),
            child_nodes: AttrChildren(RefCell::new(None)),
        },
        proto,
    )?;
    let value = Class::into_value(class);
    let weak = make_weak(&home, value.clone())?;
    registry
        .borrow_mut()
        .attributes
        .intern_wrapper(id, Persistent::save(&home, weak));
    Ok(value)
}

// https://dom.spec.whatwg.org/#dom-document-importnode
pub(crate) fn import_attr<'js>(
    ctx: &Ctx<'js>,
    target_document: NodeId,
    scope: NodeId,
    id: u64,
) -> Result<Value<'js>> {
    let state = attr_state(ctx, scope, id)?;
    let value = attr_value(ctx, scope, id)?;
    let clone = new_detached_attr(
        ctx,
        target_document,
        state.namespace,
        state.prefix,
        state.local,
        state.qualified,
    )?;
    set_attr_value(ctx, target_document, clone, value)?;
    attr_wrapper(ctx, clone)
}

pub(crate) fn new_detached_attr(
    ctx: &Ctx<'_>,
    scope: NodeId,
    namespace: String,
    prefix: Option<String>,
    local: String,
    qualified: String,
) -> Result<u64> {
    let world_rc = world_for_node(ctx, scope)?;
    let world = world_rc.borrow();
    let document = world
        .document(scope)
        .map(|parsed| NodeId {
            document: scope.document,
            node: parsed.document.base.root_node().id,
        })
        .ok_or_else(|| Exception::throw_type(ctx, "stale attribute document"))?;
    let registry = world.registry();
    drop(world);
    let id = registry
        .borrow_mut()
        .attributes
        .create(AttrState {
            scope: document,
            document,
            owner: None,
            value: String::new(),
            namespace,
            prefix,
            local,
            qualified,
        })
        .ok_or_else(|| Exception::throw_internal(ctx, "attribute ids exhausted"))?;
    Ok(id)
}

pub(crate) fn touch_attr(
    ctx: &Ctx<'_>,
    element: NodeId,
    namespace: &str,
    local: &str,
    value: &str,
) -> Result<()> {
    let registry = realm_registry(ctx)?;
    registry
        .borrow_mut()
        .attributes
        .touch(element, namespace, local, value.to_owned());
    schedule_mutation_delivery(ctx)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandlerUpdate {
    Set,
    IfAbsent,
}

// https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-content-attributes
fn update_handler_attribute(ctx: &Ctx<'_>, element: NodeId, name: &str, mode: HandlerUpdate) {
    let Some(world) = world_for_node(ctx, element).ok() else {
        return;
    };
    let (is_body, is_frameset) = {
        let world = world.borrow();
        let Some(parsed) = world.document(element) else {
            return;
        };
        let base = &parsed.document.base;
        (
            crate::dom::tree::is_html_element(base, element.node, "body"),
            crate::dom::tree::is_html_element(base, element.node, "frameset"),
        )
    };
    // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-content-attributes
    let allowed = HANDLER_ATTRIBUTES.contains(&name)
        || ((is_body || is_frameset) && WINDOW_HANDLER_NAMES.contains(&name));
    if !allowed {
        return;
    }
    // https://html.spec.whatwg.org/multipage/dom.html#body-element-event-handlers
    let target = if (is_body || is_frameset) && is_window_reflecting_handler(name) {
        if world.borrow().main_document_id() != Some(element.document_id()) {
            return;
        }
        None
    } else {
        Some(element)
    };
    if mode == HandlerUpdate::IfAbsent && world.borrow().handler_slot(target, name).is_some() {
        return;
    }
    let body = world.borrow().document(element).and_then(|parsed| {
        crate::dom::tree::attr(&parsed.document.base, element.node, name).map(ToOwned::to_owned)
    });
    let Some(body) = body else {
        if mode == HandlerUpdate::Set {
            crate::js::events::deactivate_handler(&world, target, name);
        }
        return;
    };
    // https://w3c.github.io/webappsec-csp/#should-block-inline
    let position = crate::js::error_stack_top(ctx);
    let position = position
        .as_ref()
        .map(|(url, line, column)| (url.as_str(), *line, *column));
    if !crate::js::events::handler_attribute_allowed(ctx, element, &body, position) {
        return;
    }
    world
        .borrow_mut()
        .set_handler_value(target, name, crate::js::world::HandlerValue::Raw(body));
    crate::js::events::activate_handler(&mut world.borrow_mut(), target, name);
}

// https://dom.spec.whatwg.org/#concept-node-clone
// https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-content-attributes
pub(crate) fn install_parsed_handlers(ctx: &Ctx<'_>, root: NodeId) -> Result<()> {
    let mut found: Vec<(NodeId, String)> = Vec::new();
    {
        let world = world_for_node(ctx, root)?;
        let world = world.borrow();
        let Some(parsed) = world.document(root) else {
            return Ok(());
        };
        let base = &parsed.document.base;
        let mut pending = vec![root.node];
        while let Some(node) = pending.pop() {
            let Some(tree) = base.get_node(node) else {
                continue;
            };
            pending.extend(tree.children.iter().copied());
            // https://html.spec.whatwg.org/multipage/scripting.html#the-template-element
            if let Some(contents) = crate::dom::tree::template_contents(base, node) {
                pending.push(contents);
            }
            let Some(element) = tree.data.downcast_element() else {
                continue;
            };
            for attribute in element.attrs.iter() {
                if attribute.name.ns != markup5ever::ns!() {
                    continue;
                }
                let local = attribute.name.local.as_ref();
                if crate::dom::tree::is_handler_attribute_name(local) {
                    found.push((
                        NodeId {
                            document: root.document,
                            node,
                        },
                        local.to_owned(),
                    ));
                }
            }
        }
    }
    for (element, name) in found {
        update_handler_attribute(ctx, element, &name, HandlerUpdate::IfAbsent);
    }
    Ok(())
}

// https://w3c.github.io/webappsec-csp/#create-violation-for-global
fn note_src_creator(ctx: &Ctx<'_>, element: NodeId) {
    let Some((url, line, column)) = crate::js::error_stack_top(ctx) else {
        return;
    };
    let Ok(owner) = world_for_node(ctx, element) else {
        return;
    };
    owner
        .borrow()
        .doc_mut()
        .state
        .creator_stacks
        .insert(element, crate::js::CreatorInfo { url, line, column });
}

// https://html.spec.whatwg.org/multipage/input.html#the-input-element
struct InputValueStore {
    value: String,
    dirtiness: Dirtiness,
}

// https://html.spec.whatwg.org/multipage/input.html#the-input-element
fn apply_input_value_attribute_change(ctx: &Ctx<'_>, element: NodeId, local: &str) -> Result<()> {
    let world_rc = world_for_node(ctx, element)?;
    let drives_value = {
        let world = world_rc.borrow();
        let Some(mut parsed) = world.document_mut(element) else {
            return Ok(());
        };
        if !crate::dom::tree::is_html_element(&parsed.document.base, element.node, "input") {
            return Ok(());
        }
        let dirty = parsed
            .document
            .base
            .get_node(element.node)
            .and_then(|node| node.data.downcast_element())
            .is_some_and(|input| input.form_state.dirty_value());
        crate::dom::input::sync_sanitized_value(&mut parsed.document, element.node);
        local == "value" && !dirty
    };
    // https://html.spec.whatwg.org/multipage/input.html#concept-fe-value
    if drives_value {
        world_rc.borrow_mut().clear_control_edit_state(element);
    }
    Ok(())
}

// https://html.spec.whatwg.org/multipage/interaction.html#focusable-area
fn apply_disabled_focus_fixup(ctx: &Ctx<'_>, element: NodeId) -> Result<()> {
    let world_rc = world_for_node(ctx, element)?;
    let active = {
        let world = world_rc.borrow();
        let Some(parsed) = world.document(element) else {
            return Ok(());
        };
        let base = &parsed.document.base;
        if !crate::dom::tree::is_html_element(base, element.node, "fieldset")
            || crate::dom::tree::attr(base, element.node, "disabled").is_none()
        {
            return Ok(());
        }
        let Some(active) = world.active_element(element.document_id()) else {
            return Ok(());
        };
        let mut inside = false;
        let mut cursor = base.get_node(active.node).and_then(|tree| tree.parent);
        while let Some(current) = cursor {
            if current == element.node {
                inside = true;
                break;
            }
            cursor = base.get_node(current).and_then(|tree| tree.parent);
        }
        if !inside {
            return Ok(());
        }
        active
    };
    if !super::is_focusable(ctx, active)? {
        super::blur_node(ctx, active)?;
    }
    Ok(())
}

// https://html.spec.whatwg.org/multipage/form-elements.html#the-select-element
fn apply_select_attribute_change(ctx: &Ctx<'_>, element: NodeId, local: &str) -> Result<()> {
    let world = world_for_node(ctx, element)?;
    let world = world.borrow();
    let Some(mut parsed) = world.document_mut(element) else {
        return Ok(());
    };
    let base = &parsed.document.base;
    let is_option = crate::dom::tree::is_html_element(base, element.node, "option");
    let is_select = crate::dom::tree::is_html_element(base, element.node, "select");
    if local == "selected" && is_option {
        crate::dom::forms::option_selected_attribute_changed(&mut parsed, element.node);
        return Ok(());
    }
    if (local == "multiple" || local == "size") && is_select {
        crate::dom::forms::select_attribute_changed(&mut parsed, element.node, local);
        return Ok(());
    }
    if local == "disabled"
        && let Some(select) = crate::dom::forms::option_select_owner(base, element.node)
    {
        crate::dom::forms::select_attribute_changed(&mut parsed, select, "disabled");
    }
    Ok(())
}

// https://html.spec.whatwg.org/multipage/input.html#the-input-element
fn apply_input_type_change(ctx: &Ctx<'_>, element: NodeId, previous: Option<&str>) -> Result<()> {
    let old = crate::dom::input::InputType::from_attribute(previous);
    let world_rc = world_for_node(ctx, element)?;
    let (new, current) = {
        let world = world_rc.borrow();
        let Some(parsed) = world.document(element) else {
            return Ok(());
        };
        let base = &parsed.document.base;
        let Some(new) = crate::dom::input::input_type(base, element.node) else {
            return Ok(());
        };
        (
            new,
            crate::dom::input::raw_value(&parsed, element.node, old),
        )
    };
    if old == new {
        return Ok(());
    }
    let store = input_type_store(ctx, &world_rc, element, old, new, &current)?;
    if let Some(store) = store {
        let world = world_rc.borrow();
        let Some(mut parsed) = world.document_mut(element) else {
            return Ok(());
        };
        parsed
            .document
            .base
            .mutate()
            .set_value(element.node, store.value, store.dirtiness);
    }
    apply_input_selection(&world_rc, element, old, new);
    // https://html.spec.whatwg.org/multipage/input.html#the-input-element
    world_rc.borrow_mut().clear_control_edit_state(element);
    apply_radio_group_after_type_change(&world_rc, element, new);
    Ok(())
}

// https://html.spec.whatwg.org/multipage/input.html#radio-button-group
fn apply_radio_group_after_type_change(
    world: &Rc<RefCell<World>>,
    element: NodeId,
    new: crate::dom::input::InputType,
) {
    if new != crate::dom::input::InputType::Radio {
        return;
    }
    let uncheck = {
        let world = world.borrow();
        let Some(parsed) = world.document(element) else {
            return;
        };
        let base = &parsed.document.base;
        let checked = base
            .get_node(element.node)
            .and_then(|node| node.data.downcast_element())
            .is_some_and(blitz_dom::ElementData::checkedness);
        if !checked {
            return;
        }
        let name = crate::dom::tree::attr(base, element.node, "name")
            .unwrap_or_default()
            .to_owned();
        crate::dom::forms::radio_group_members(base, element.document, &name, element.node)
    };
    if uncheck.is_empty() {
        return;
    }
    let world = world.borrow();
    let Some(mut parsed) = world.document_mut(element) else {
        return;
    };
    let mut mutator = parsed.document.base.mutate();
    for member in uncheck {
        mutator.set_checkedness(member.node, false, Dirtiness::Keep);
    }
}

// https://html.spec.whatwg.org/multipage/input.html#the-input-element
fn input_type_store(
    ctx: &Ctx<'_>,
    world: &Rc<RefCell<World>>,
    element: NodeId,
    old: crate::dom::input::InputType,
    new: crate::dom::input::InputType,
    current: &str,
) -> Result<Option<InputValueStore>> {
    let (attribute, dirty) = {
        let world = world.borrow();
        let Some(parsed) = world.document(element) else {
            return Ok(None);
        };
        let base = &parsed.document.base;
        (
            crate::dom::tree::attr(base, element.node, "value").map(ToOwned::to_owned),
            base.get_node(element.node)
                .and_then(|node| node.data.downcast_element())
                .is_some_and(|element| element.form_state.dirty_value()),
        )
    };
    let old_mode = old.value_mode();
    let new_mode = new.value_mode();
    // https://html.spec.whatwg.org/multipage/input.html#the-input-element
    if old_mode == crate::dom::input::ValueMode::Current
        && matches!(
            new_mode,
            crate::dom::input::ValueMode::Default | crate::dom::input::ValueMode::DefaultOn
        )
    {
        let value = sanitize_current(world, element, old, current);
        if !value.is_empty() {
            set_attribute_sync(ctx, element, "value", &value)?;
        }
        return Ok(None);
    }
    if old_mode == crate::dom::input::ValueMode::Current
        && new_mode == crate::dom::input::ValueMode::Current
    {
        return Ok(Some(InputValueStore {
            value: sanitize_current(world, element, new, current),
            dirtiness: if dirty {
                Dirtiness::Set
            } else {
                Dirtiness::Keep
            },
        }));
    }
    if old_mode != crate::dom::input::ValueMode::Current
        && new_mode == crate::dom::input::ValueMode::Current
    {
        // https://html.spec.whatwg.org/multipage/input.html#the-input-element
        let raw = attribute.unwrap_or_default();
        return Ok(Some(InputValueStore {
            value: sanitize_current(world, element, new, &raw),
            dirtiness: Dirtiness::Clear,
        }));
    }
    Ok(None)
}

// https://html.spec.whatwg.org/multipage/input.html#the-input-element
fn apply_input_selection(
    world: &Rc<RefCell<World>>,
    element: NodeId,
    old: crate::dom::input::InputType,
    new: crate::dom::input::InputType,
) {
    if !old.selection_applies() && new.selection_applies() {
        world.borrow_mut().set_selection(
            element,
            0,
            0,
            crate::documents::SelectionDirection::Directionless,
        );
    }
}

fn sanitize_current(
    world: &Rc<RefCell<World>>,
    element: NodeId,
    kind: crate::dom::input::InputType,
    value: &str,
) -> String {
    let world = world.borrow();
    world
        .document_mut(element)
        .map_or_else(String::new, |mut parsed| {
            crate::dom::input::sanitize_with_device(
                &mut parsed.document.base,
                element.node,
                kind,
                value,
            )
        })
}

// https://html.spec.whatwg.org/multipage/semantics.html#meta-referrer
// https://html.spec.whatwg.org/multipage/semantics.html#attr-meta-http-equiv-refresh
fn refresh_meta_pragmas(ctx: &Ctx<'_>, element: NodeId, local: &str) {
    if !matches!(local, "name" | "content" | "http-equiv") {
        return;
    }
    let is_meta = world_for_node(ctx, element).is_ok_and(|owner| {
        owner.borrow().document(element).is_some_and(|parsed| {
            crate::dom::tree::is_html_element(&parsed.document.base, element.node, "meta")
        })
    });
    if !is_meta {
        return;
    }
    crate::js::bindings::node::document::apply_meta_referrer(ctx, element);
    crate::js::bindings::node::document::apply_meta_refresh(ctx, element);
}

// https://html.spec.whatwg.org/multipage/interactive-elements.html#the-details-element-attr-attribute-change-steps
fn apply_open_attribute_change(
    ctx: &Ctx<'_>,
    element: NodeId,
    previous: Option<&str>,
) -> Result<()> {
    let owner = world_for_node(ctx, element)?;
    let open = {
        let world = owner.borrow();
        world.document(element).and_then(|parsed| {
            let base = &parsed.document.base;
            crate::dom::tree::is_html_element(base, element.node, "details")
                .then(|| crate::dom::tree::attr(base, element.node, "open").is_some())
        })
    };
    if let Some(open) = open {
        let old_open = previous.is_some();
        if old_open != open {
            owner.borrow_mut().queue_toggle_task(
                element,
                if old_open { "open" } else { "closed" },
                if open { "open" } else { "closed" },
            );
        }
    }
    Ok(())
}

// https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
// https://html.spec.whatwg.org/multipage/images.html#updating-the-image-data
// https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-content-attributes
pub(crate) fn after_attribute_change(
    ctx: &Ctx<'_>,
    element: NodeId,
    local: &str,
    previous: Option<&str>,
) -> Result<()> {
    refresh_meta_pragmas(ctx, element, local);
    if crate::dom::tree::is_handler_attribute_name(local) {
        update_handler_attribute(ctx, element, local, HandlerUpdate::Set);
    }
    if local == "open" {
        apply_open_attribute_change(ctx, element, previous)?;
    }
    if local == "type" {
        apply_input_type_change(ctx, element, previous)?;
    }
    if matches!(local, "selected" | "multiple" | "size" | "disabled") {
        apply_select_attribute_change(ctx, element, local)?;
    }
    if local == "disabled" {
        apply_disabled_focus_fixup(ctx, element)?;
    }
    if matches!(
        local,
        "value" | "min" | "max" | "step" | "multiple" | "colorspace" | "alpha"
    ) {
        apply_input_value_attribute_change(ctx, element, local)?;
    }
    // https://html.spec.whatwg.org/multipage/semantics.html#the-base-element
    // https://w3c.github.io/webappsec-csp/#is-base-allowed-for-document
    if local == "href" {
        let owner = world_for_node(ctx, element)?;
        let is_base = owner.borrow().document(element).is_some_and(|parsed| {
            crate::dom::tree::is_html_element(&parsed.document.base, element.node, "base")
        });
        if is_base {
            owner.borrow_mut().apply_base_element(element);
        }
    }
    if local != "src" && local != "srcdoc" {
        return Ok(());
    }
    let (is_iframe, is_img, is_script) = world_for_node(ctx, element)
        .ok()
        .and_then(|owner| {
            owner.borrow().document(element).map(|parsed| {
                let base = &parsed.document.base;
                (
                    crate::dom::tree::is_html_element(base, element.node, "iframe"),
                    crate::dom::tree::is_html_element(base, element.node, "img"),
                    crate::dom::tree::is_html_element(base, element.node, "script"),
                )
            })
        })
        .unwrap_or((false, false, false));
    if !is_iframe && !is_img && !is_script {
        return Ok(());
    }
    let world = world(ctx)?;
    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
    let srcdoc = if is_iframe && matches!(local, "srcdoc" | "src") {
        let has_srcdoc = world.borrow().document(element).is_some_and(|parsed| {
            crate::dom::tree::attr(&parsed.document.base, element.node, "srcdoc").is_some()
        });
        if local == "srcdoc" && has_srcdoc {
            world.borrow().document(element).and_then(|parsed| {
                crate::dom::tree::attr(&parsed.document.base, element.node, "srcdoc")
                    .map(ToOwned::to_owned)
            })
        } else if local == "src" && has_srcdoc {
            // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
            return Ok(());
        } else {
            None
        }
    } else {
        None
    };
    let spec = world
        .borrow()
        .document(element)
        .and_then(|parsed| {
            crate::dom::tree::attr(&parsed.document.base, element.node, "src")
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default();
    // https://w3c.github.io/webappsec-csp/#create-violation-for-global
    if is_img || is_script {
        note_src_creator(ctx, element);
    }
    // https://html.spec.whatwg.org/multipage/images.html#reacting-to-dom-mutations
    if is_img {
        return Ok(());
    }
    let connected = world
        .borrow()
        .document(element)
        .is_some_and(|parsed| crate::dom::tree::is_connected(&parsed.document.base, element.node));
    if !connected {
        return Ok(());
    }
    if is_iframe {
        navigate_from_attribute_change(ctx, element, true, &spec, srcdoc)?;
    } else {
        navigate_from_attribute_change(ctx, element, false, &spec, None)?;
    }
    Ok(())
}

// https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
// https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
fn navigate_from_attribute_change(
    ctx: &Ctx<'_>,
    element: NodeId,
    is_iframe: bool,
    spec: &str,
    srcdoc: Option<String>,
) -> Result<()> {
    let world = world(ctx)?;
    if !is_iframe {
        let run = crate::js::dynamic_script_run_mode(&world.borrow(), element);
        world.borrow_mut().queue_script(element, run);
        return Ok(());
    }
    if let Some(markup) = srcdoc {
        world
            .borrow_mut()
            .queue_frame_navigation(FrameNavigation::srcdoc(
                NavigationTarget::Container(element),
                markup,
            ));
        return Ok(());
    }
    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#attr-iframe-referrerpolicy
    let referrer_policy = world.borrow().document(element).and_then(|parsed| {
        crate::dom::tree::attr(&parsed.document.base, element.node, "referrerpolicy")
            .and_then(net::ReferrerPolicy::parse)
    });
    world.borrow_mut().queue_frame_navigation(
        FrameNavigation::get(NavigationTarget::Container(element), spec.to_owned())
            .with_referrer_policy(referrer_policy),
    );
    Ok(())
}

pub(crate) fn remove_attribute_sync(
    ctx: &Ctx<'_>,
    element: NodeId,
    namespace: &str,
    local: &str,
    by_namespace: bool,
) -> Result<()> {
    let world_rc = world_for_node(ctx, element)?;
    let removed = {
        let world = world_rc.borrow();
        let Some(mut parsed) = world.document_mut(element) else {
            return Ok(());
        };
        let removed = parsed
            .document
            .base
            .get_node(element.node)
            .and_then(|node| node.data.downcast_element())
            .and_then(|data| {
                data.attrs
                    .iter()
                    .find(|attribute| {
                        if by_namespace {
                            attribute.name.ns.as_str() == namespace
                                && attribute.name.local.as_str() == local
                        } else {
                            qualified_name_eq(&attribute.name, local)
                        }
                    })
                    .map(|attribute| (attribute.name.clone(), attribute.value.clone()))
            });
        if let Some((name, value)) = removed.as_ref() {
            parsed.document.remember_attribute(
                element.node,
                local,
                crate::dom_string::DomString::default(),
            );
            // https://w3c.github.io/aria/#enumerated-attribute-values-html
            // https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#reflecting-content-attributes-in-idl-attributes:element
            parsed.document.clear_enumerated_null(element.node, local);
            parsed.document.clear_element_reference(element.node, local);
            parsed
                .document
                .base
                .mutate()
                .clear_attribute(element.node, name.clone());
            parsed.document.record(JournalEntry::Attributes {
                target: element,
                // https://dom.spec.whatwg.org/#handle-attribute-changes
                name: name.local.as_str().to_owned(),
                namespace: name.ns.as_str().to_owned(),
                old_value: Some(value.clone()),
            });
        }
        removed
    };
    let (changed, previous) = match removed {
        Some((name, value)) => {
            let namespace = name.ns.as_str().to_owned();
            let changed = name.local.as_str().to_owned();
            // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#nonce-attributes
            if changed == "nonce" && namespace.is_empty() {
                world_rc
                    .borrow()
                    .doc_mut()
                    .state
                    .nonce_slots
                    .remove(&element);
            }
            let registry = world_rc.borrow().registry();
            registry
                .borrow_mut()
                .attributes
                .touch(element, &namespace, &changed, value.clone());
            registry
                .borrow_mut()
                .attributes
                .detach(element, &namespace, &changed);
            (changed, Some(value))
        }
        None => (local.to_owned(), None),
    };
    if namespace.is_empty() {
        after_attribute_change(ctx, element, &changed, previous.as_deref())?;
    }
    schedule_mutation_delivery(ctx)
}

fn element_attribute(
    base: &blitz_dom::BaseDocument,
    id: crate::dom::tree::BlitzId,
    namespace: &str,
    local: &str,
) -> Option<(Option<String>, String, String)> {
    let attribute = base
        .get_node(id)?
        .data
        .downcast_element()?
        .attrs
        .iter()
        .find(|attribute| {
            attribute.name.ns.as_str() == namespace && attribute.name.local.as_str() == local
        })?;
    Some((
        attribute
            .name
            .prefix
            .as_ref()
            .map(markup5ever::Prefix::as_str)
            .filter(|prefix| !prefix.is_empty())
            .map(ToString::to_string),
        qualified_name(&attribute.name),
        attribute.value.clone(),
    ))
}

fn attribute_ns_value(
    base: &blitz_dom::BaseDocument,
    id: crate::dom::tree::BlitzId,
    namespace: &str,
    local: &str,
) -> Option<String> {
    element_attribute(base, id, namespace, local).map(|(_, _, value)| value)
}

// https://dom.spec.whatwg.org/#concept-element-attributes-set
pub(crate) fn set_attribute_sync(
    ctx: &Ctx<'_>,
    element: NodeId,
    local: &str,
    value: &str,
) -> Result<()> {
    let world_rc = world_for_node(ctx, element)?;
    let world = world_rc.borrow();
    let Some(mut parsed) = world.document_mut(element) else {
        return Ok(());
    };
    let (name, old_value) = {
        let base = &parsed.document.base;
        let Some(data) = base
            .get_node(element.node)
            .and_then(|node| node.data.downcast_element())
        else {
            return Err(Exception::throw_type(
                ctx,
                "attribute target is not an element",
            ));
        };
        // https://dom.spec.whatwg.org/#concept-element-attributes-get-by-name
        let name = data
            .attrs
            .iter()
            .find(|attribute| qualified_name_eq(&attribute.name, local))
            .map_or_else(
                // https://dom.spec.whatwg.org/#concept-element-attributes-set-value
                || {
                    QualName::new(
                        None,
                        markup5ever::Namespace::from(""),
                        LocalName::from(local),
                    )
                },
                |attribute| attribute.name.clone(),
            );
        let old_value = crate::dom::tree::attr_by_qualified_name(base, element.node, local)
            .map(ToOwned::to_owned);
        (name, old_value)
    };
    let namespace = name.ns.as_str().to_owned();
    parsed
        .document
        .base
        .mutate()
        .set_attribute(element.node, name.clone(), value);
    parsed.document.remember_attribute(
        element.node,
        local,
        crate::dom_string::DomString::from(value),
    );
    // https://w3c.github.io/aria/#enumerated-attribute-values-html
    // https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#reflecting-content-attributes-in-idl-attributes:element
    parsed.document.clear_enumerated_null(element.node, local);
    parsed.document.clear_element_reference(element.node, local);
    parsed.document.record(JournalEntry::Attributes {
        target: element,
        // https://dom.spec.whatwg.org/#handle-attribute-changes
        name: name.local.as_str().to_owned(),
        namespace: namespace.clone(),
        old_value: old_value.clone(),
    });
    drop(parsed);
    drop(world);
    // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#nonce-attributes
    if local == "nonce" && namespace.is_empty() {
        // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#nonce-attributes
        world_rc
            .borrow()
            .doc_mut()
            .state
            .nonce_slots
            .insert(element, value.to_owned());
    }
    // https://html.spec.whatwg.org/multipage/scripting.html#script-force-async
    if local == "async" && namespace.is_empty() {
        world_rc.borrow_mut().clear_script_force_async(element);
    }
    touch_attr(ctx, element, &namespace, local, value)?;
    if namespace.is_empty() {
        after_attribute_change(ctx, element, local, old_value.as_deref())?;
    }
    schedule_mutation_delivery(ctx)
}

// https://dom.spec.whatwg.org/#concept-element-attributes-set
pub(crate) fn set_attribute_node<'js>(
    ctx: &Ctx<'js>,
    element: NodeId,
    attr: &Value<'js>,
) -> Result<Value<'js>> {
    let class = Class::<JsAttr>::from_js(ctx, attr.clone())
        .map_err(|_| Exception::throw_type(ctx, "argument is not an Attr"))?;
    let (id, scope) = {
        let attr = class.borrow();
        (attr.id, attr.scope.0)
    };
    let state = attr_state(ctx, scope, id)?;
    let owner = attr_owner(ctx, scope, id);
    if let Some(owner) = owner
        && owner != element
    {
        return Err(throw_dom(
            ctx,
            "InUseAttributeError",
            "attribute is already associated with another element",
        ));
    }
    let value = attr_value(ctx, scope, id)?;
    let previous = attached_attr_id(ctx, element, &state.namespace, &state.local)?;
    // https://dom.spec.whatwg.org/#concept-element-attributes-set
    if previous == Some(id) {
        return Ok(attr.clone());
    }
    let (previous, old_value) = {
        let world_rc = world_for_node(ctx, element)?;
        let world = world_rc.borrow();
        let mut parsed = world
            .document_mut(element)
            .ok_or_else(|| Exception::throw_type(ctx, "no document"))?;
        let old_value = attribute_ns_value(
            &parsed.document.base,
            element.node,
            &state.namespace,
            &state.local,
        );
        let registry = world.registry();
        let previous = registry
            .borrow_mut()
            .attributes
            .attach(id, &mut parsed.document.base, element, value)
            .map_err(|err| match err {
                AttrAttachError::Stale => Exception::throw_type(ctx, "stale attribute"),
                AttrAttachError::InUse => throw_dom(
                    ctx,
                    "InUseAttributeError",
                    "attribute is already associated with another element",
                ),
                AttrAttachError::NotAnElement => throw_dom(
                    ctx,
                    "HierarchyRequestError",
                    "attribute target is not an element",
                ),
            })?;
        parsed.document.record(JournalEntry::Attributes {
            target: element,
            // https://dom.spec.whatwg.org/#handle-attribute-changes
            name: state.local.clone(),
            namespace: state.namespace.clone(),
            old_value: old_value.clone(),
        });
        (previous, old_value)
    };
    if state.namespace.is_empty() {
        after_attribute_change(ctx, element, &state.local, old_value.as_deref())?;
    }
    schedule_mutation_delivery(ctx)?;
    match previous {
        Some(previous) => attr_wrapper(ctx, previous),
        None => Ok(Value::new_null(ctx.clone())),
    }
}
