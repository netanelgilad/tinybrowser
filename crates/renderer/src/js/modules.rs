use std::collections::{HashMap, HashSet};
use std::time::Duration;

use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{Ctx, Error, Module, Result};
use url::Url;

use crate::protocol::DialRequest;

type SpecifierMap = Vec<(String, Option<Url>)>;
type ScopesMap = Vec<(String, SpecifierMap)>;

// https://html.spec.whatwg.org/multipage/webappapis.html#hostloadimportedmodule
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DynamicImportError {
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    Fetch,
    // https://html.spec.whatwg.org/multipage/webappapis.html#parse-a-module
    Parse,
}

// https://html.spec.whatwg.org/multipage/webappapis.html#module-map
#[derive(Default)]
pub(crate) struct ModuleMap {
    entries: HashMap<Url, FetchedModule>,
}

pub(crate) struct FetchedModule {
    // https://html.spec.whatwg.org/multipage/webappapis.html#concept-module-script-source-text
    pub(crate) source: Vec<u8>,
    // https://html.spec.whatwg.org/multipage/webappapis.html#concept-module-script-base-url
    pub(crate) base_url: Url,
    // https://html.spec.whatwg.org/multipage/webappapis.html#concept-script-referrer-policy
    pub(crate) referrer_policy: net::ReferrerPolicy,
    // https://html.spec.whatwg.org/multipage/webappapis.html#script-fetch-options
    pub(crate) credentials: net::cors::CredentialsMode,
    // https://html.spec.whatwg.org/multipage/webappapis.html#script-fetch-options
    pub(crate) nonce: String,
    // https://html.spec.whatwg.org/multipage/webappapis.html#concept-script-base-url
    pub(crate) base_line: u32,
    // https://html.spec.whatwg.org/multipage/webappapis.html#concept-script-base-url
    pub(crate) inline: bool,
    // https://tc39.es/ecma262/#sec-source-text-module-record
    pub(crate) requests: Option<Vec<Url>>,
}

impl ModuleMap {
    pub(crate) fn get(&self, url: &Url) -> Option<&FetchedModule> {
        self.entries.get(url)
    }

    pub(crate) fn get_mut(&mut self, url: &Url) -> Option<&mut FetchedModule> {
        self.entries.get_mut(url)
    }

    pub(crate) fn insert(&mut self, url: Url, module: FetchedModule) -> Option<FetchedModule> {
        self.entries.insert(url, module)
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}

// https://html.spec.whatwg.org/multipage/webappapis.html#import-maps
#[derive(Clone, Debug, Default)]
pub(crate) struct ImportMap {
    imports: SpecifierMap,
    scopes: ScopesMap,
    integrity: HashMap<String, String>,
    // https://html.spec.whatwg.org/multipage/webappapis.html#resolved-module-set
    resolved_module_set: HashSet<(String, String)>,
}

impl ImportMap {
    pub(crate) fn clear(&mut self) {
        self.imports.clear();
        self.scopes.clear();
        self.integrity.clear();
        self.resolved_module_set.clear();
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#resolve-a-module-integrity-metadata
    pub(crate) fn integrity(&self, url: &Url) -> Option<String> {
        self.integrity.get(url.as_str()).cloned()
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#parse-an-import-map-string
    pub(crate) fn parse(input: &str, base_url: &Url) -> std::result::Result<Self, ()> {
        let parsed: serde_json::Value = serde_json::from_str(input).map_err(|_| ())?;
        let serde_json::Value::Object(root) = parsed else {
            return Err(());
        };
        let imports = match root.get("imports") {
            Some(serde_json::Value::Object(map)) => sort_and_normalize_specifier_map(map, base_url),
            Some(_) => return Err(()),
            None => Vec::new(),
        };
        let scopes = match root.get("scopes") {
            Some(serde_json::Value::Object(map)) => sort_and_normalize_scopes(map, base_url)?,
            Some(_) => return Err(()),
            None => Vec::new(),
        };
        let integrity = match root.get("integrity") {
            Some(serde_json::Value::Object(map)) => normalize_integrity_map(map, base_url),
            Some(_) => return Err(()),
            None => HashMap::new(),
        };
        Ok(Self {
            imports,
            scopes,
            integrity,
            resolved_module_set: HashSet::new(),
        })
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#merge-existing-and-new-import-maps
    pub(crate) fn merge(&mut self, incoming: Self) {
        for (scope, entries) in incoming.scopes {
            let entries: SpecifierMap = entries
                .into_iter()
                .filter(|(rule_key, _)| {
                    !self.resolved_module_set.iter().any(|(base, normalized)| {
                        scope_matches(&scope, base) && specifier_rule_matches(rule_key, normalized)
                    })
                })
                .collect();
            if entries.is_empty() {
                continue;
            }
            if let Some((_, existing)) = self.scopes.iter_mut().find(|(key, _)| *key == scope) {
                merge_specifier_entries(existing, entries);
            } else {
                self.scopes.push((scope, entries));
            }
        }
        self.scopes
            .sort_by(|(a, _), (b, _)| cmp_code_units_desc(a, b));
        let filtered_imports: SpecifierMap = incoming
            .imports
            .into_iter()
            .filter(|(rule_key, _)| {
                !self
                    .resolved_module_set
                    .iter()
                    .any(|(_, normalized)| specifier_rule_matches(rule_key, normalized))
            })
            .collect();
        merge_specifier_entries(&mut self.imports, filtered_imports);
        for (url, value) in incoming.integrity {
            self.integrity.entry(url).or_insert(value);
        }
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#resolve-a-module-specifier
    pub(crate) fn resolve(
        &mut self,
        specifier: &str,
        base_url: &Url,
    ) -> std::result::Result<Url, ()> {
        let as_url = resolve_url_like_module_specifier(specifier, base_url);
        let normalized = as_url.as_ref().map_or(specifier, Url::as_str);
        let base_serialized = base_url.as_str();
        let resolved = self
            .scopes
            .iter()
            .find_map(|(scope_prefix, scope_imports)| {
                scope_matches(scope_prefix, base_serialized)
                    .then(|| resolve_imports_match(normalized, as_url.as_ref(), scope_imports))?
            })
            .or_else(|| resolve_imports_match(normalized, as_url.as_ref(), &self.imports))
            .unwrap_or_else(|| as_url.clone().ok_or(()))?;
        // https://html.spec.whatwg.org/multipage/webappapis.html#add-module-to-resolved-module-set
        self.resolved_module_set
            .insert((base_serialized.to_owned(), normalized.to_owned()));
        Ok(resolved)
    }
}

fn scope_matches(scope_prefix: &str, base_url: &str) -> bool {
    base_url == scope_prefix || (scope_prefix.ends_with('/') && base_url.starts_with(scope_prefix))
}

fn specifier_rule_matches(rule_key: &str, normalized: &str) -> bool {
    rule_key == normalized || (rule_key.ends_with('/') && normalized.starts_with(rule_key))
}

// https://html.spec.whatwg.org/multipage/webappapis.html#code-unit-less-than
fn cmp_code_units_desc(a: &str, b: &str) -> std::cmp::Ordering {
    b.encode_utf16().cmp(a.encode_utf16())
}

// https://html.spec.whatwg.org/multipage/webappapis.html#resolve-a-url-like-module-specifier
fn resolve_url_like_module_specifier(specifier: &str, base_url: &Url) -> Option<Url> {
    if specifier.starts_with('/') || specifier.starts_with("./") || specifier.starts_with("../") {
        return base_url.join(specifier).ok();
    }
    Url::parse(specifier).ok()
}

// https://url.spec.whatwg.org/#is-special
fn is_special_scheme(url: &Url) -> bool {
    matches!(
        url.scheme(),
        "http" | "https" | "ws" | "wss" | "ftp" | "file"
    )
}

// https://html.spec.whatwg.org/multipage/webappapis.html#normalize-a-specifier-key
fn normalize_specifier_key(specifier_key: &str, base_url: &Url) -> Option<String> {
    if specifier_key.is_empty() {
        return None;
    }
    if let Some(url) = resolve_url_like_module_specifier(specifier_key, base_url) {
        return Some(url.into());
    }
    Some(specifier_key.to_owned())
}

// https://html.spec.whatwg.org/multipage/webappapis.html#sort-and-normalize-a-module-specifier-map
fn sort_and_normalize_specifier_map(
    original: &serde_json::Map<String, serde_json::Value>,
    base_url: &Url,
) -> SpecifierMap {
    let mut normalized = HashMap::with_capacity(original.len());
    for (specifier_key, value) in original {
        let Some(key) = normalize_specifier_key(specifier_key, base_url) else {
            continue;
        };
        let Some(text) = value.as_str() else {
            normalized.insert(key, None);
            continue;
        };
        let Some(address) = resolve_url_like_module_specifier(text, base_url) else {
            normalized.insert(key, None);
            continue;
        };
        if key.ends_with('/') && !address.as_str().ends_with('/') {
            normalized.insert(key, None);
            continue;
        }
        normalized.insert(key, Some(address));
    }
    let mut entries: SpecifierMap = normalized.into_iter().collect();
    entries.sort_by(|(a, _), (b, _)| cmp_code_units_desc(a, b));
    entries
}

// https://html.spec.whatwg.org/multipage/webappapis.html#sort-and-normalize-scopes
fn sort_and_normalize_scopes(
    original: &serde_json::Map<String, serde_json::Value>,
    base_url: &Url,
) -> std::result::Result<ScopesMap, ()> {
    let mut scopes = HashMap::with_capacity(original.len());
    for (prefix, value) in original {
        let serde_json::Value::Object(map) = value else {
            return Err(());
        };
        let Ok(url) = base_url.join(prefix) else {
            continue;
        };
        scopes.insert(
            url.to_string(),
            sort_and_normalize_specifier_map(map, base_url),
        );
    }
    let mut entries: ScopesMap = scopes.into_iter().collect();
    entries.sort_by(|(a, _), (b, _)| cmp_code_units_desc(a, b));
    Ok(entries)
}

// https://html.spec.whatwg.org/multipage/webappapis.html#normalize-a-module-integrity-map
fn normalize_integrity_map(
    original: &serde_json::Map<String, serde_json::Value>,
    base_url: &Url,
) -> HashMap<String, String> {
    let mut normalized = HashMap::new();
    for (key, value) in original {
        let Some(url) = resolve_url_like_module_specifier(key, base_url) else {
            continue;
        };
        let Some(integrity) = value.as_str() else {
            continue;
        };
        normalized.insert(url.into(), integrity.to_owned());
    }
    normalized
}

fn merge_specifier_entries(
    target: &mut Vec<(String, Option<Url>)>,
    incoming: Vec<(String, Option<Url>)>,
) {
    for (key, value) in incoming {
        if !target.iter().any(|(existing, _)| *existing == key) {
            target.push((key, value));
        }
    }
    target.sort_by(|(a, _), (b, _)| cmp_code_units_desc(a, b));
}

// https://html.spec.whatwg.org/multipage/webappapis.html#resolve-an-imports-match
fn resolve_imports_match(
    normalized: &str,
    as_url: Option<&Url>,
    specifier_map: &[(String, Option<Url>)],
) -> Option<std::result::Result<Url, ()>> {
    for (key, value) in specifier_map {
        if key == normalized {
            return Some(value.clone().ok_or(()));
        }
        if key.ends_with('/')
            && normalized.starts_with(key.as_str())
            && as_url.is_none_or(is_special_scheme)
        {
            let Some(resolution_result) = value else {
                return Some(Err(()));
            };
            let after_prefix = &normalized[key.len()..];
            let Ok(url) = resolution_result.join(after_prefix) else {
                return Some(Err(()));
            };
            if !url.as_str().starts_with(resolution_result.as_str()) {
                return Some(Err(()));
            }
            return Some(Ok(url));
        }
    }
    None
}

pub(super) struct WebModuleResolver;

impl Resolver for WebModuleResolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> Result<String> {
        // https://tc39.es/ecma262/#sec-hostresolveimportedmodule
        // https://html.spec.whatwg.org/multipage/webappapis.html#resolve-a-module-specifier
        let throw_resolve = || {
            rquickjs::Exception::throw_type(
                ctx,
                &format!("Failed to resolve module specifier '{name}'"),
            )
        };
        let world = super::bindings::world(ctx).ok();
        let base = match Url::parse(base) {
            Ok(base) => world.as_ref().map_or(base.clone(), |world| {
                let world = world.borrow();
                world
                    .doc()
                    .state
                    .module_map
                    .get(&base)
                    .map_or(base, |module| module.base_url.clone())
            }),
            Err(_) => world
                .as_ref()
                .map(|world| world.borrow().doc().document_url.clone())
                .ok_or_else(throw_resolve)?,
        };
        let resolved = match world {
            Some(world) => {
                let world = world.borrow();
                resolve_module_specifier(&world, &base, name)
            }
            None => resolve_url_like_module_specifier(name, &base)
                .ok_or(())
                .and_then(|url| match url.scheme() {
                    "http" | "https" | "blob" | "data" => Ok(url),
                    _ => Err(()),
                }),
        }
        .map_err(|()| throw_resolve())?;
        Ok(resolved.into())
    }
}

// https://html.spec.whatwg.org/multipage/webappapis.html#module-map
pub(crate) fn module_graph_loaded(world: &super::World, url: &Url) -> bool {
    let mut pending = vec![url.clone()];
    let mut seen = HashSet::new();
    while let Some(url) = pending.pop() {
        if !seen.insert(url.clone()) {
            continue;
        }
        let requests = {
            let doc = world.doc();
            match doc.state.module_map.get(&url) {
                Some(module) => match &module.requests {
                    Some(requests) => requests.clone(),
                    None => return false,
                },
                None => return false,
            }
        };
        pending.extend(requests);
    }
    true
}

// https://html.spec.whatwg.org/multipage/webappapis.html#hostresolveimportedmodule
pub(crate) fn resolve_module_reference(
    world: &super::World,
    basename: &str,
    specifier: &str,
) -> Option<(Url, Url)> {
    let base = Url::parse(basename)
        .ok()
        .or_else(|| world.doc().state.current_script_url.clone())
        .or_else(|| world.doc().base_url.clone())
        .unwrap_or_else(|| world.doc().document_url.clone());
    let base = {
        let doc = world.doc();
        if let Some(module) = doc.state.module_map.get(&base) {
            module.base_url.clone()
        } else {
            // https://html.spec.whatwg.org/multipage/webappapis.html#script-fetch-options
            let mut base = base;
            if base.fragment().is_some_and(|fragment| {
                fragment.contains("inline-script-") || fragment.contains("timer-script")
            }) {
                base.set_fragment(None);
            }
            base
        }
    };
    resolve_module_specifier(world, &base, specifier)
        .ok()
        .map(|url| (base, url))
}

// https://html.spec.whatwg.org/multipage/webappapis.html#resolve-a-module-specifier
pub(crate) fn resolve_module_specifier(
    world: &super::World,
    base_url: &Url,
    specifier: &str,
) -> std::result::Result<Url, ()> {
    let resolved = world.doc_mut().import_map.resolve(specifier, base_url)?;
    match resolved.scheme() {
        // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
        "http" | "https" | "blob" | "data" => Ok(resolved),
        _ => Err(()),
    }
}

pub(super) struct WebModuleLoader;

impl Loader for WebModuleLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        attributes: Option<ImportAttributes<'js>>,
    ) -> Result<Module<'js, Declared>> {
        if attributes.is_some() {
            return Err(Error::new_loading(name));
        }
        load_module(ctx, name).map_err(|error| match error {
            // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
            Error::Loading { .. } => rquickjs::Exception::throw_type(
                ctx,
                &format!("Failed to fetch dynamically imported module: {name}"),
            ),
            other => other,
        })
    }
}

fn module_request_blocked(
    world_rc: &std::rc::Rc<std::cell::RefCell<super::World>>,
    ctx: &Ctx<'_>,
    name: &str,
    origin: &url::Origin,
    csp: &crate::csp::List,
    destination: crate::csp::Destination,
    nonce: &str,
) -> Result<()> {
    let Ok(url) = url::Url::parse(name) else {
        return Ok(());
    };
    let violations = {
        let world = world_rc.borrow();
        let doc = world.doc();
        csp.check_request(
            origin,
            &doc.document_url,
            &url,
            destination,
            Some(crate::csp::ScriptRequest {
                nonce,
                parser_inserted: false,
                integrity: "",
            }),
        )
    };
    if violations.is_empty() {
        return Ok(());
    }
    let blocked = crate::csp::blocks(&violations);
    let target = super::bindings::main_document(ctx).ok();
    world_rc
        .borrow_mut()
        .queue_csp_violations(target, violations);
    if blocked {
        return Err(Error::new_loading(name));
    }
    Ok(())
}

// https://html.spec.whatwg.org/multipage/webappapis.html#hostgetimportmetaproperties
fn declare_module<'js>(
    ctx: &Ctx<'js>,
    name: &str,
    base_url: &Url,
    source: impl Into<Vec<u8>>,
) -> Result<Module<'js, Declared>> {
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    let world = super::bindings::world(ctx).ok();
    let previous = world.as_ref().map(|world| {
        let world = world.borrow();
        let mut doc = world.doc_mut();
        let previous = (
            doc.state.declaring_module,
            doc.state.current_script_url.take(),
        );
        doc.state.declaring_module = true;
        doc.state.current_script_url = Some(base_url.clone());
        previous
    });
    // https://infra.spec.whatwg.org/#utf-8-decode
    let bytes: Vec<u8> = source.into();
    let decoded = String::from_utf8_lossy(&bytes);
    let source = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    let module = Module::declare(ctx.clone(), name, source.as_bytes().to_vec());
    if let (Some(world), Some(previous)) = (world, previous) {
        let world = world.borrow();
        let mut doc = world.doc_mut();
        doc.state.declaring_module = previous.0;
        doc.state.current_script_url = previous.1;
    }
    let module = module?;
    module.meta()?.set("url", base_url.as_str())?;
    let resolve_base = base_url.clone();
    // https://html.spec.whatwg.org/multipage/webappapis.html#hostgetimportmetaproperties
    let resolve = rquickjs::Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>, specifier: String| -> rquickjs::Result<String> {
            let world = super::bindings::world(&ctx)?;
            resolve_module_specifier(&world.borrow(), &resolve_base, &specifier)
                .map(|url| url.to_string())
                .map_err(|()| {
                    rquickjs::Exception::throw_type(
                        &ctx,
                        &format!("Failed to resolve module specifier \"{specifier}\""),
                    )
                })
        },
    )?;
    module.meta()?.set("resolve", resolve)?;
    Ok(module)
}

// https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-imported-module-script
fn resolve_module_requests(
    world: &super::World,
    base_url: &Url,
    requests: Vec<String>,
) -> Result<Vec<Url>> {
    requests
        .into_iter()
        .map(|request| {
            resolve_module_specifier(world, base_url, &request)
                .map_err(|()| Error::new_resolving(base_url.as_str(), request.as_str()))
        })
        .collect()
}

// https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
pub(super) fn declare_cached<'js>(
    ctx: &Ctx<'js>,
    name: &str,
) -> Result<(Module<'js, Declared>, Vec<Url>)> {
    let world = super::bindings::world(ctx)?;
    let url = Url::parse(name).map_err(|_| Error::new_loading(name))?;
    if let Some(module) = Module::get_loaded(ctx, name)? {
        let (base_url, cached) = {
            let world = world.borrow();
            let doc = world.doc();
            doc.state
                .module_map
                .get(&url)
                .map_or((url.clone(), None), |entry| {
                    (entry.base_url.clone(), entry.requests.clone())
                })
        };
        let requests = if let Some(requests) = cached {
            requests
        } else {
            let world = world.borrow();
            resolve_module_requests(&world, &base_url, module.requests()?)?
        };
        if let Some(entry) = world
            .borrow()
            .doc_mut()
            .state
            .module_map
            .get_mut(&url)
            .filter(|entry| entry.requests.is_none())
        {
            entry.requests = Some(requests.clone());
        }
        return Ok((module, requests));
    }
    let (source, base_url, requests) = {
        let world = world.borrow();
        let doc = world.doc();
        let Some(module) = doc.state.module_map.get(&url) else {
            return Err(Error::new_loading(name));
        };
        (
            module.source.clone(),
            module.base_url.clone(),
            module.requests.clone(),
        )
    };
    let module = declare_module(ctx, name, &base_url, source)?;
    let requests = if let Some(requests) = requests {
        requests
    } else {
        let world = world.borrow();
        resolve_module_requests(&world, &base_url, module.requests()?)?
    };
    {
        let world = world.borrow();
        let mut doc = world.doc_mut();
        if let Some(entry) = doc.state.module_map.get_mut(&url) {
            entry.requests.get_or_insert_with(|| requests.clone());
        }
    }
    Ok((module, requests))
}

// https://html.spec.whatwg.org/multipage/webappapis.html#fetch-an-inline-module-script-graph
pub(crate) fn prefetch_inline_module(
    world: &std::rc::Rc<std::cell::RefCell<super::World>>,
    element: crate::dom::tree::NodeId,
    name: &Url,
    source: &str,
    base_url: &Url,
    line: u32,
) {
    if world.borrow().doc().state.module_map.get(name).is_some() {
        return;
    }
    let previous_root = {
        let world = world.borrow();
        let mut doc = world.doc_mut();
        let previous = doc.state.module_fetch_root;
        doc.state.module_fetch_root = Some(element);
        previous
    };
    let inputs = module_fetch_inputs(&world.borrow(), name.as_str());
    world.borrow().doc_mut().state.module_fetch_root = previous_root;
    {
        let world = world.borrow();
        let mut doc = world.doc_mut();
        doc.state.module_map.insert(
            name.clone(),
            FetchedModule {
                source: source.as_bytes().to_vec(),
                base_url: base_url.clone(),
                referrer_policy: inputs.referrer_policy,
                credentials: inputs.credentials,
                nonce: inputs.nonce,
                base_line: line,
                inline: true,
                requests: None,
            },
        );
    }
    let Some(context) = world.borrow().realm_context.clone() else {
        return;
    };
    let _ = context.with(|ctx| -> Result<()> {
        if declare_cached(&ctx, name.as_str()).is_err() {
            let _ = ctx.catch();
        }
        Ok(())
    });
}

// https://html.spec.whatwg.org/multipage/webappapis.html#run-a-module-script
pub(super) enum ModuleEvalFailure {
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-the-descendants-of-and-link-a-module-script
    Link,
    Runtime(rquickjs::Persistent<rquickjs::Value<'static>>),
    Pending,
}

pub(super) fn eval_cached(ctx: &Ctx<'_>, name: &str) -> std::result::Result<(), ModuleEvalFailure> {
    let (module, _) = declare_cached(ctx, name).map_err(|_| ModuleEvalFailure::Link)?;
    let (_, promise) = module.eval().map_err(|_| ModuleEvalFailure::Link)?;
    match promise.finish::<()>() {
        Ok(()) => Ok(()),
        // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-module-script
        Err(Error::WouldBlock) => Err(ModuleEvalFailure::Pending),
        Err(_) => {
            let caught = ctx.catch();
            Err(ModuleEvalFailure::Runtime(rquickjs::Persistent::save(
                ctx, caught,
            )))
        }
    }
}

// https://html.spec.whatwg.org/multipage/webappapis.html#report-an-exception
pub(super) fn module_error_location(world: &super::World, name: &str) -> (u32, String) {
    let doc = world.doc();
    let Ok(url) = Url::parse(name) else {
        return (0, name.to_owned());
    };
    let Some(module) = doc.state.module_map.get(&url) else {
        return (0, name.to_owned());
    };
    if module.inline {
        (module.base_line, doc.document_url.to_string())
    } else {
        (0, module.base_url.to_string())
    }
}

#[derive(Clone)]
pub(crate) struct ModuleFetchInputs {
    pub(crate) initiator: url::Origin,
    pub(crate) referrer: Url,
    pub(crate) referrer_policy: net::ReferrerPolicy,
    pub(crate) request_policy: crate::protocol::RequestPolicy,
    pub(crate) csp: crate::csp::List,
    pub(crate) nonce: String,
    pub(crate) destination: crate::csp::Destination,
    pub(crate) partition_key: Option<String>,
    pub(crate) credentials: net::cors::CredentialsMode,
    cookie_policy: net::CookiePolicy,
}

impl ModuleFetchInputs {
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    pub(crate) fn request(
        &self,
        policy: crate::protocol::RequestPolicy,
        url: &Url,
        referrer: &Url,
        referrer_policy: net::ReferrerPolicy,
    ) -> DialRequest {
        let mut request = DialRequest::new(policy, url, &self.initiator);
        request.cookie_policy = self.cookie_policy;
        request.partition_key.clone_from(&self.partition_key);
        request.referrer = crate::protocol::ReferrerRequest::Client {
            url: referrer.clone(),
        };
        request.csp = Some(Box::new(crate::RedirectGate::new(
            self.csp.clone(),
            &self.initiator,
            self.destination,
        )));
        request.referrer_policy = referrer_policy;
        request
    }

    pub(crate) fn root_request(&self, url: &Url) -> DialRequest {
        self.request(
            self.request_policy,
            url,
            &self.referrer,
            self.referrer_policy,
        )
    }

    pub(crate) fn child_request(
        &self,
        url: &Url,
        referrer: &Url,
        referrer_policy: net::ReferrerPolicy,
    ) -> DialRequest {
        self.request(
            crate::protocol::RequestPolicy::ModuleScript {
                credentials: self.credentials,
            },
            url,
            referrer,
            referrer_policy,
        )
    }
}

pub(crate) fn module_fetch_inputs(world: &crate::js::World, name: &str) -> ModuleFetchInputs {
    let effective_csp = world.effective_csp();
    let partition_key = world.partition_key();
    let doc = world.doc();
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-the-descendants-of-and-link-a-module-script
    let script = doc.state.module_fetch_root.or(doc.state.current_script);
    let script_options = world.script_fetch_options(script, name);
    let nonce = script_options.nonce.clone();
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    let worker_root = doc.state.module_client_origin.is_some() && name == doc.document_url.as_str();
    let initiator = doc
        .state
        .module_client_origin
        .clone()
        .unwrap_or_else(|| doc.origin.clone());
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    let credentials = doc
        .state
        .module_credentials
        .unwrap_or(script_options.credentials);
    let policy = if worker_root {
        // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
        crate::protocol::RequestPolicy::ModuleWorkerScript { credentials }
    } else {
        crate::protocol::RequestPolicy::ModuleScript { credentials }
    };
    let worker = matches!(
        world.kind,
        crate::js::world::GlobalKind::DedicatedWorker { .. }
            | crate::js::world::GlobalKind::SharedWorker { .. }
    );
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    let referrer_url = if worker && !worker_root {
        if doc.state.declaring_module {
            doc.state
                .current_script_url
                .clone()
                .unwrap_or_else(|| doc.document_url.clone())
        } else {
            doc.document_url.clone()
        }
    } else {
        doc.referrer_url.clone()
    };
    // https://w3c.github.io/webappsec-referrer-policy/#integration-with-html
    let (referrer_policy, csp, destination) =
        if worker && !worker_root && !doc.state.declaring_module {
            (
                doc.state.worker_referrer_policy.unwrap_or_default(),
                doc.state
                    .worker_module_csp
                    .clone()
                    .unwrap_or_else(|| doc.policy.csp.clone()),
                crate::csp::Destination::Script,
            )
        } else {
            (
                script_options
                    .referrer_policy
                    .or(doc.policy.referrer_policy)
                    .unwrap_or_default(),
                // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
                if worker {
                    doc.state
                        .worker_owner_csp
                        .clone()
                        .unwrap_or_else(|| doc.policy.csp.clone())
                } else {
                    effective_csp
                },
                // https://w3c.github.io/webappsec-csp/#effective-directive-for-a-request
                if worker && !worker_root {
                    crate::csp::Destination::Worker
                } else {
                    crate::csp::Destination::Script
                },
            )
        };
    ModuleFetchInputs {
        initiator,
        referrer: referrer_url,
        referrer_policy,
        request_policy: policy,
        csp,
        nonce,
        destination,
        partition_key,
        credentials,
        cookie_policy: world.doc().same_site_cookie_policy.into(),
    }
}

// https://w3c.github.io/webappsec-referrer-policy/#integration-with-html
// https://html.spec.whatwg.org/multipage/browsers.html#initialize-a-policy-container-from-a-fetch-response
fn record_worker_script_response(
    world_rc: &std::rc::Rc<std::cell::RefCell<super::World>>,
    name: &str,
    headers: &[(String, String)],
) {
    let worker_root = {
        let world = world_rc.borrow();
        let doc = world.doc();
        doc.state.module_client_origin.is_some() && name == doc.document_url.as_str()
    };
    if !worker_root {
        return;
    }
    let policy = net::ReferrerPolicy::from_header(
        headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case("referrer-policy"))
            .map(|(_, value)| value.as_str()),
    );
    let world = world_rc.borrow();
    let mut doc = world.doc_mut();
    doc.state.worker_referrer_policy = policy;
    let mut csp = doc.policy.csp.clone();
    csp.append(crate::csp::List::from_headers(
        net::combined_header_in(headers, "content-security-policy").as_deref(),
        net::combined_header_in(headers, "content-security-policy-report-only").as_deref(),
    ));
    doc.state.worker_module_csp = Some(csp);
}

// https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
pub(super) fn load_module<'js>(ctx: &Ctx<'js>, name: &str) -> Result<Module<'js, Declared>> {
    let world_rc = super::bindings::world(ctx)?;
    let worker = {
        let world = world_rc.borrow();
        matches!(
            world.kind,
            crate::js::world::GlobalKind::DedicatedWorker { .. }
                | crate::js::world::GlobalKind::SharedWorker { .. }
        )
    };
    if !worker {
        let (module, _) = declare_cached(ctx, name)?;
        return Ok(module);
    }
    if let Some(module) = Module::get_loaded(ctx, name)? {
        return Ok(module);
    }
    load_module_dialing(ctx, name)
}

// https://html.spec.whatwg.org/multipage/workers.html#worker-processing-model
fn load_module_dialing<'js>(ctx: &Ctx<'js>, name: &str) -> Result<Module<'js, Declared>> {
    let world_rc = super::bindings::world(ctx)?;
    let Ok(url) = Url::parse(name) else {
        return Err(Error::new_loading(name));
    };
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    if url.scheme() == "blob" || url.scheme() == "data" {
        let source = if url.scheme() == "blob" {
            world_rc
                .borrow()
                .object_url_contents(name)
                .map(|contents| contents.to_string())
        } else {
            crate::engine::decode_data_url_bounded(name)
                .map(|(_, body)| String::from_utf8_lossy(&body).into_owned())
        };
        let Some(source) = source else {
            return Err(Error::new_loading(name));
        };
        return declare_module(ctx, name, &url, source);
    }
    let inputs = {
        let world = world_rc.borrow();
        module_fetch_inputs(&world, name)
    };
    // https://w3c.github.io/webappsec-csp/#should-block-request
    module_request_blocked(
        &world_rc,
        ctx,
        name,
        &inputs.initiator,
        &inputs.csp,
        inputs.destination,
        &inputs.nonce,
    )?;

    let request = inputs.root_request(&url);
    let outcome = world_rc
        .borrow()
        .runtime
        .services
        .dial_blocking(request, Duration::from_secs(30))
        .map_err(|_| Error::new_loading(name))?;
    record_worker_script_response(&world_rc, name, &outcome.headers);
    let final_url = &outcome.final_url;
    if final_url != &url {
        let violations = {
            let world = world_rc.borrow();
            let doc = world.doc();
            inputs.csp.check_redirected_request(
                &doc.origin,
                &doc.document_url,
                final_url,
                &url,
                inputs.destination,
            )
        };
        if !violations.is_empty() {
            let blocked = crate::csp::blocks(&violations);
            let target = super::bindings::main_document(ctx).ok();
            world_rc
                .borrow_mut()
                .queue_csp_violations(target, violations);
            if blocked {
                return Err(Error::new_loading(name));
            }
        }
    }
    if !(200..300).contains(&outcome.status)
        || !super::javascript_module_mime(outcome.content_type.as_deref())
    {
        return Err(Error::new_loading(name));
    }
    let crate::protocol::ResponseBody::Bytes(body) = outcome.body else {
        return Err(Error::new_loading(name));
    };
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    declare_module(ctx, outcome.final_url.as_str(), &outcome.final_url, body)
}

#[cfg(test)]
mod tests {
    use super::ImportMap;
    use url::Url;

    #[test]
    fn compiled_module_lists_static_requests() {
        let runtime = rquickjs::Runtime::new().expect("runtime");
        let ctx = rquickjs::Context::full(&runtime).expect("context");
        ctx.with(|ctx| {
            let module = rquickjs::Module::declare(
                ctx.clone(),
                "https://example.test/a.js",
                "import './b.js';\nexport * from './c.js';\n",
            )
            .expect("declare");
            assert_eq!(
                module.requests().expect("requests"),
                vec!["./b.js".to_owned(), "./c.js".to_owned()]
            );
        });
    }

    #[test]
    fn import_map_resolves_bare_prefix_scoped_and_null_entries() {
        let base = Url::parse("https://example.test/app/page.html").expect("base");
        let mut map = ImportMap::parse(
            r#"{
              "imports": {
                "react": "https://cdn.example/react.js",
                "pkg/": "./vendor/pkg/",
                "blocked": null
              },
              "scopes": {
                "/app/admin/": {
                  "react": "https://cdn.example/react-admin.js"
                }
              }
            }"#,
            &base,
        )
        .expect("parse");

        assert_eq!(
            map.resolve("react", &base).expect("react").as_str(),
            "https://cdn.example/react.js"
        );
        assert_eq!(
            map.resolve("pkg/sub.js", &base).expect("prefix").as_str(),
            "https://example.test/app/vendor/pkg/sub.js"
        );
        assert!(map.resolve("blocked", &base).is_err());
        assert!(map.resolve("unmapped", &base).is_err());

        let admin = Url::parse("https://example.test/app/admin/index.js").expect("admin");
        assert_eq!(
            map.resolve("react", &admin).expect("scoped").as_str(),
            "https://cdn.example/react-admin.js"
        );

        let incoming = ImportMap::parse(
            r#"{
              "imports": {
                "react": "https://cdn.example/react-second.js",
                "extra": "/extra.js"
              }
            }"#,
            &base,
        )
        .expect("incoming");
        map.merge(incoming);
        assert_eq!(
            map.resolve("react", &base).expect("existing wins").as_str(),
            "https://cdn.example/react.js"
        );
        assert_eq!(
            map.resolve("extra", &base).expect("merged").as_str(),
            "https://example.test/extra.js"
        );
    }

    #[test]
    fn import_map_integrity_ignores_bare_keys_and_keys_by_resolved_url() {
        let base = Url::parse("https://example.test/dir/page.html").expect("base");
        let map = ImportMap::parse(
            r#"{
              "imports": {
                "bare": "./real.js"
              },
              "integrity": {
                "bare": "sha384-bare",
                "./specifier.js": "sha384-specifier",
                "./real.js": "sha384-real",
                "resources/x.js": "sha384-bare-looking"
              }
            }"#,
            &base,
        )
        .expect("parse");

        let real = Url::parse("https://example.test/dir/real.js").expect("real");
        assert_eq!(map.integrity(&real).as_deref(), Some("sha384-real"));
        let specifier = Url::parse("https://example.test/dir/specifier.js").expect("specifier");
        assert_eq!(
            map.integrity(&specifier).as_deref(),
            Some("sha384-specifier")
        );
        let bare_url = Url::parse("https://example.test/dir/bare").expect("bare");
        assert_eq!(map.integrity(&bare_url), None);
        let bare_looking = Url::parse("https://example.test/dir/resources/x.js").expect("x");
        assert_eq!(map.integrity(&bare_looking), None);
    }
}
