// https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-module-script-tree
// https://html.spec.whatwg.org/multipage/webappapis.html#fetching-the-descendants-of-a-module-script

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use url::Url;

use super::{DialContext, Document, QueuedDial, Task};
use crate::dom::tree::NodeId;
use crate::js::modules::{
    DynamicImportError, FetchedModule, ModuleFetchInputs, module_fetch_inputs,
};
use crate::protocol::{DialOutcome, ResponseBody};
use crate::task_queue::{RealmId, TaskSource};

use crate::js::world;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct ModuleJobId(u64);

#[derive(Default)]
pub(super) struct ModuleFetches {
    next: u64,
    jobs: HashMap<ModuleJobId, ModuleJob>,
    // https://html.spec.whatwg.org/multipage/webappapis.html#module-map
    flights: HashMap<Url, Vec<ModuleJobId>>,
}

struct ModuleJob {
    realm: RealmId,
    inputs: ModuleFetchInputs,
    continuation: ModuleContinuation,
    element: Option<NodeId>,
    name: Url,
    delays_load: bool,
    stack: Vec<ModuleRequest>,
    visited: HashSet<Url>,
    waiting: HashSet<Url>,
}

struct ModuleRequest {
    url: Url,
    referrer: Url,
    referrer_policy: net::ReferrerPolicy,
    root: bool,
}

pub(super) enum ModuleContinuation {
    Deferred {
        element: NodeId,
    },
    DynamicScript {
        element: NodeId,
    },
    Preload {
        element: NodeId,
    },
    Import {
        realm: RealmId,
        token: rquickjs::Persistent<rquickjs::Value<'static>>,
        basename: String,
        specifier: String,
    },
}

pub(super) enum ModuleRoot {
    External(Url),
    Inline {
        name: Url,
        source: String,
        base_url: Url,
        line: u32,
    },
}

enum ModuleStep {
    Declare(Url),
    Immediate(Url),
    Fetch {
        url: Url,
        referrer: Url,
        referrer_policy: net::ReferrerPolicy,
        root: bool,
    },
    Done,
    Wait,
}

impl Document {
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    pub(super) fn start_module_job(
        &mut self,
        realm: RealmId,
        inputs: ModuleFetchInputs,
        continuation: ModuleContinuation,
        element: Option<NodeId>,
        root: ModuleRoot,
        root_checked: bool,
    ) {
        let name = match &root {
            ModuleRoot::External(url) => url.clone(),
            ModuleRoot::Inline { name, .. } => name.clone(),
        };
        let delays_load = !matches!(
            continuation,
            ModuleContinuation::Import { .. } | ModuleContinuation::Preload { .. }
        );
        if let ModuleRoot::Inline {
            name,
            source,
            base_url,
            line,
        } = root
        {
            let referrer_policy = inputs.referrer_policy;
            let credentials = inputs.credentials;
            let nonce = inputs.nonce.clone();
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            let requests = doc
                .state
                .module_map
                .get(&name)
                .and_then(|module| module.requests.clone());
            doc.state.module_map.insert(
                name,
                FetchedModule {
                    source: source.into_bytes(),
                    base_url,
                    referrer_policy,
                    credentials,
                    nonce,
                    base_line: line,
                    inline: true,
                    requests,
                },
            );
        }
        let id = ModuleJobId(self.module_fetches.next);
        self.module_fetches.next = self.module_fetches.next.wrapping_add(1);
        let root_request = !matches!(continuation, ModuleContinuation::Import { .. });
        let stack_referrer = inputs.referrer.clone();
        let stack_referrer_policy = inputs.referrer_policy;
        self.module_fetches.jobs.insert(
            id,
            ModuleJob {
                realm,
                inputs,
                continuation,
                element,
                name: name.clone(),
                delays_load,
                stack: vec![ModuleRequest {
                    url: name,
                    referrer: stack_referrer,
                    referrer_policy: stack_referrer_policy,
                    root: root_request,
                }],
                visited: HashSet::new(),
                waiting: HashSet::new(),
            },
        );
        self.advance_module_job(id, root_checked);
    }

    fn advance_module_job(&mut self, id: ModuleJobId, root_checked: bool) {
        loop {
            let step = self.next_module_step(id);
            match step {
                ModuleStep::Declare(url) => {
                    if let Err(error) = self.expand_module_job(id, &url) {
                        self.fail_module_job(id, error);
                        return;
                    }
                }
                ModuleStep::Immediate(url) => {
                    if self.load_immediate_module(id, &url).is_err() {
                        self.fail_module_job(id, DynamicImportError::Fetch);
                        return;
                    }
                    if let Err(error) = self.expand_module_job(id, &url) {
                        self.fail_module_job(id, error);
                        return;
                    }
                }
                ModuleStep::Fetch {
                    url,
                    referrer,
                    referrer_policy,
                    root,
                } => {
                    if self
                        .start_module_fetch(
                            id,
                            &url,
                            &referrer,
                            referrer_policy,
                            root,
                            root_checked,
                        )
                        .is_err()
                    {
                        self.fail_module_job(id, DynamicImportError::Fetch);
                        return;
                    }
                }
                ModuleStep::Done => {
                    self.finish_module_job_by_id(id, None);
                    return;
                }
                ModuleStep::Wait => return,
            }
        }
    }

    fn next_module_step(&mut self, id: ModuleJobId) -> ModuleStep {
        let Some(job) = self.module_fetches.jobs.get_mut(&id) else {
            return ModuleStep::Done;
        };
        loop {
            let Some(request) = job.stack.pop() else {
                return if job.waiting.is_empty() {
                    ModuleStep::Done
                } else {
                    ModuleStep::Wait
                };
            };
            if job.visited.contains(&request.url) {
                continue;
            }
            // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-the-descendants-of-and-link-a-module-script
            if job.waiting.contains(&request.url) {
                continue;
            }
            let entry = {
                let world = self.world.borrow();
                let doc = world.doc();
                doc.state.module_map.get(&request.url).map(|module| {
                    (
                        module.requests.clone(),
                        module.base_url.clone(),
                        module.referrer_policy,
                    )
                })
            };
            match entry {
                Some((Some(requests), base_url, referrer_policy)) => {
                    job.visited.insert(request.url);
                    push_module_requests(&mut job.stack, requests, &base_url, referrer_policy);
                }
                Some((None, _, _)) => {
                    job.visited.insert(request.url.clone());
                    return ModuleStep::Declare(request.url);
                }
                None if request.url.scheme() == "data" || request.url.scheme() == "blob" => {
                    job.visited.insert(request.url.clone());
                    return ModuleStep::Immediate(request.url);
                }
                None => {
                    return ModuleStep::Fetch {
                        url: request.url,
                        referrer: request.referrer,
                        referrer_policy: request.referrer_policy,
                        root: request.root,
                    };
                }
            }
        }
    }

    fn expand_module_job(
        &mut self,
        id: ModuleJobId,
        url: &Url,
    ) -> Result<(), crate::js::modules::DynamicImportError> {
        let realm = self
            .module_fetches
            .jobs
            .get(&id)
            .ok_or_else(engine_declaration_error)?
            .realm;
        self.declare_module_requests(realm, url)?;
        let (requests, base_url, referrer_policy) = {
            let world = self.world.borrow();
            let doc = world.doc();
            let module = doc
                .state
                .module_map
                .get(url)
                .ok_or_else(engine_declaration_error)?;
            (
                module.requests.clone().unwrap_or_default(),
                module.base_url.clone(),
                module.referrer_policy,
            )
        };
        let job = self
            .module_fetches
            .jobs
            .get_mut(&id)
            .ok_or_else(engine_declaration_error)?;
        push_module_requests(&mut job.stack, requests, &base_url, referrer_policy);
        Ok(())
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    fn start_module_fetch(
        &mut self,
        id: ModuleJobId,
        url: &Url,
        referrer: &Url,
        referrer_policy: net::ReferrerPolicy,
        root: bool,
        root_checked: bool,
    ) -> Result<(), ()> {
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(());
        }
        let (element, inputs, delays_load) = {
            let Some(job) = self.module_fetches.jobs.get(&id) else {
                return Err(());
            };
            (job.element, job.inputs.clone(), job.delays_load)
        };
        // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-the-descendants-of-and-link-a-module-script
        if let Some(waiters) = self.module_fetches.flights.get_mut(url) {
            waiters.push(id);
            if let Some(job) = self.module_fetches.jobs.get_mut(&id) {
                job.waiting.insert(url.clone());
            }
            return Ok(());
        }
        if !(root && root_checked) {
            let target = element.or_else(|| self.document_node());
            let violations = {
                let world = self.world.borrow();
                let doc = world.doc();
                inputs.csp.check_request(
                    &inputs.initiator,
                    &doc.document_url,
                    url,
                    inputs.destination,
                    Some(crate::csp::ScriptRequest {
                        nonce: &inputs.nonce,
                        parser_inserted: false,
                        integrity: "",
                    }),
                )
            };
            if !violations.is_empty()
                && let Some(target) = target
            {
                self.fire_csp_violations(target, &violations);
            }
            if crate::csp::blocks(&violations) {
                return Err(());
            }
        }
        let request = if root {
            inputs.root_request(url)
        } else {
            inputs.child_request(url, referrer, referrer_policy)
        };
        let integrity = {
            let world = self.world.borrow();
            world.doc().import_map.integrity(url)
        };
        let dial = QueuedDial {
            context: DialContext::ModuleScript {
                job: id,
                delays_load,
            },
            req: request,
            started: Instant::now(),
            ancestors: Vec::new(),
            integrity,
        };
        self.queue_dial(dial);
        self.module_fetches
            .flights
            .entry(url.clone())
            .or_default()
            .push(id);
        if let Some(job) = self.module_fetches.jobs.get_mut(&id) {
            job.waiting.insert(url.clone());
        }
        Ok(())
    }

    fn load_immediate_module(&mut self, id: ModuleJobId, url: &Url) -> Result<(), ()> {
        let Some((referrer_policy, credentials, nonce)) =
            self.module_fetches.jobs.get(&id).map(|job| {
                (
                    job.inputs.referrer_policy,
                    job.inputs.credentials,
                    job.inputs.nonce.clone(),
                )
            })
        else {
            return Err(());
        };
        let source = {
            let world = self.world.borrow();
            match url.scheme() {
                // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
                "blob" => world
                    .object_url_contents(url.as_str())
                    .map(|contents| contents.to_string().into_bytes()),
                "data" => {
                    crate::engine::decode_data_url_bounded(url.as_str()).map(|(_, body)| body)
                }
                _ => None,
            }
        };
        let Some(source) = source else {
            return Err(());
        };
        let world = self.world.borrow();
        let mut doc = world.doc_mut();
        doc.state.module_map.insert(
            url.clone(),
            FetchedModule {
                source,
                base_url: url.clone(),
                referrer_policy,
                credentials,
                nonce,
                base_line: 0,
                inline: false,
                requests: None,
            },
        );
        Ok(())
    }

    fn declare_module_requests(
        &mut self,
        realm: RealmId,
        url: &Url,
    ) -> Result<(), crate::js::modules::DynamicImportError> {
        self.realm_js(realm)
            .ok_or_else(engine_declaration_error)?
            .declare_module(url.as_str())
            .map(|_| ())
    }

    fn realm_js(&self, realm: RealmId) -> Option<&crate::js::JsRealm> {
        if self.world.borrow().realm_id() == realm {
            self.js.as_ref()
        } else {
            self.isolated_js.get(&realm).map(|(_, js)| js)
        }
    }

    pub(super) fn finish_module_fetch(
        &mut self,
        id: ModuleJobId,
        request_url: &Url,
        outcome: DialOutcome,
        integrity: Option<&str>,
    ) {
        let Some(jobs) = self.module_fetches.flights.remove(request_url) else {
            return;
        };
        if !jobs.contains(&id) {
            return;
        }
        let Some((element, destination, credentials, nonce, fallback_referrer_policy)) =
            self.module_fetches.jobs.get(&id).map(|job| {
                (
                    job.element,
                    job.inputs.destination,
                    job.inputs.credentials,
                    job.inputs.nonce.clone(),
                    job.inputs.referrer_policy,
                )
            })
        else {
            return;
        };
        let blocked = outcome.final_url != *request_url
            && self.response_url_blocked(&outcome.final_url, request_url, destination, element);
        let ResponseBody::Bytes(source) = outcome.body else {
            self.fail_module_jobs(&jobs, DynamicImportError::Fetch);
            return;
        };
        // https://www.w3.org/TR/SRI/#verify-integrity
        let integrity_ok =
            integrity.is_none_or(|metadata| crate::csp::integrity_verifies(metadata, &source));
        if blocked
            || !(200..300).contains(&outcome.status)
            || !crate::js::javascript_module_mime(outcome.content_type.as_deref())
            || !integrity_ok
        {
            self.fail_module_jobs(&jobs, DynamicImportError::Fetch);
            return;
        }
        let referrer_policy = net::ReferrerPolicy::from_header(
            outcome
                .headers
                .iter()
                .filter(|(header, _)| header.eq_ignore_ascii_case("referrer-policy"))
                .map(|(_, value)| value.as_str()),
        )
        .unwrap_or(fallback_referrer_policy);
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.state.module_map.insert(
                request_url.clone(),
                FetchedModule {
                    source,
                    base_url: outcome.final_url.clone(),
                    referrer_policy,
                    credentials,
                    nonce,
                    base_line: 0,
                    inline: false,
                    requests: None,
                },
            );
        }
        for job_id in &jobs {
            if let Some(job) = self.module_fetches.jobs.get_mut(job_id) {
                job.waiting.remove(request_url);
                let referrer = job.inputs.referrer.clone();
                let referrer_policy = job.inputs.referrer_policy;
                job.stack.push(ModuleRequest {
                    url: request_url.clone(),
                    referrer,
                    referrer_policy,
                    root: false,
                });
            }
        }
        for job_id in jobs {
            self.advance_module_job(job_id, false);
        }
    }

    pub(super) fn fail_module_job(&mut self, id: ModuleJobId, error: DynamicImportError) {
        let Some(job) = self.module_fetches.jobs.get(&id) else {
            return;
        };
        let urls: Vec<Url> = job.waiting.iter().cloned().collect();
        let mut jobs = vec![id];
        for url in urls {
            if let Some(mut waiters) = self.module_fetches.flights.remove(&url) {
                jobs.append(&mut waiters);
            }
        }
        let jobs: HashSet<ModuleJobId> = jobs.into_iter().collect();
        self.fail_module_jobs(&jobs.into_iter().collect::<Vec<_>>(), error);
    }

    fn fail_module_jobs(&mut self, jobs: &[ModuleJobId], error: DynamicImportError) {
        for id in jobs {
            self.finish_module_job_by_id(*id, Some(error));
        }
    }

    fn finish_module_job_by_id(&mut self, id: ModuleJobId, error: Option<DynamicImportError>) {
        let Some(job) = self.module_fetches.jobs.remove(&id) else {
            return;
        };
        self.module_fetches.flights.retain(|_, jobs| {
            jobs.retain(|job| *job != id);
            !jobs.is_empty()
        });
        self.finish_module_job(job, error);
        // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-module-script
        self.retry_pending_module_evals();
        self.maybe_finish_document_end();
    }

    fn finish_module_job(&mut self, job: ModuleJob, error: Option<DynamicImportError>) {
        match job.continuation {
            ModuleContinuation::Deferred { element } => {
                self.settle_deferred_module(element, job.name, error.is_some());
            }
            ModuleContinuation::DynamicScript { element } => {
                if !self.element_in_document(element) {
                    return;
                }
                if error.is_some() {
                    self.record_event(crate::protocol::RendererEvent::ScriptFailed);
                    self.tasks
                        .push(TaskSource::DomManipulation, Task::NodeError(element));
                    return;
                }
                let external = self.module_script_from_external_file(element);
                match self.eval_module_script(element, &job.name) {
                    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-the-descendants-of-and-link-a-module-script
                    Err(crate::js::ModuleEvalError::Link) => {
                        self.record_event(crate::protocol::RendererEvent::ScriptFailed);
                        self.tasks
                            .push(TaskSource::DomManipulation, Task::NodeError(element));
                    }
                    Err(crate::js::ModuleEvalError::Runtime) => {
                        self.record_event(crate::protocol::RendererEvent::ScriptFailed);
                        // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
                        if external {
                            self.tasks
                                .push(TaskSource::DomManipulation, Task::NodeLoad(element));
                        }
                    }
                    // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
                    Ok(()) => {
                        if external {
                            self.tasks
                                .push(TaskSource::DomManipulation, Task::NodeLoad(element));
                        }
                    }
                    Err(crate::js::ModuleEvalError::Pending) => {
                        // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
                        if external {
                            self.tasks
                                .push(TaskSource::DomManipulation, Task::NodeLoad(element));
                        }
                        self.pending_module_evals.push(super::PendingModuleEval {
                            element,
                            name: job.name.clone(),
                            load_fired: external,
                        });
                    }
                }
                self.adopt_js_work();
            }
            // https://html.spec.whatwg.org/multipage/links.html#link-type-modulepreload
            ModuleContinuation::Preload { element } => {
                if !self.element_in_document(element) {
                    return;
                }
                if error.is_some_and(|error| error == DynamicImportError::Fetch) {
                    self.tasks
                        .push(TaskSource::DomManipulation, Task::NodeError(element));
                } else {
                    self.tasks
                        .push(TaskSource::DomManipulation, Task::NodeLoad(element));
                }
            }
            ModuleContinuation::Import {
                realm,
                token,
                basename,
                specifier,
            } => {
                self.fire_realm(realm, |js| match error {
                    Some(error) => js.fail_dynamic_import(token, &specifier, error),
                    None => js.finish_dynamic_import(token, &basename, &specifier),
                });
            }
        }
    }

    fn settle_deferred_module(&mut self, element: NodeId, name: Url, failed: bool) {
        if let Some(module) = self.deferred_modules.iter_mut().find(|module| {
            matches!(
                module,
                super::DeferredModule::Waiting { element: waiting }
                    if *waiting == element
            )
        }) {
            *module = if failed {
                super::DeferredModule::Failed(element)
            } else {
                super::DeferredModule::Ready { element, name }
            };
        }
    }

    pub(super) fn has_waiting_deferred_modules(&self) -> bool {
        self.deferred_modules
            .iter()
            .any(|module| matches!(module, super::DeferredModule::Waiting { .. }))
    }

    pub(super) fn maybe_finish_document_end(&mut self) {
        if self.pending_document_end
            || self.world.borrow().doc().parser_active
            || self.running_scripts > 0
            || self.has_waiting_deferred_modules()
        {
            return;
        }
        let ready_state = self.world.borrow().main_ready_state();
        if ready_state == crate::ReadyState::Complete
            || (ready_state == crate::ReadyState::Interactive && self.dom_content_loaded_fired)
        {
            return;
        }
        // https://html.spec.whatwg.org/multipage/parsing.html#the-end
        self.pending_document_end = true;
        self.tasks
            .push(TaskSource::DomManipulation, Task::DocumentEnd);
    }

    pub(super) fn start_dynamic_import(&mut self, request: world::DynamicImportRequest) {
        let world::DynamicImportRequest {
            realm,
            token,
            basename,
            specifier,
            base_url,
            url,
            credentials,
            nonce,
            referrer_policy,
            destination,
        } = request;
        let inputs = {
            let world = self.world.borrow();
            let mut inputs = module_fetch_inputs(&world, url.as_str());
            inputs.referrer = base_url.clone();
            inputs.credentials = credentials;
            inputs.request_policy = crate::protocol::RequestPolicy::ModuleScript { credentials };
            inputs.nonce = nonce;
            inputs.destination = destination;
            if let Some(policy) = referrer_policy {
                inputs.referrer_policy = policy;
            }
            if let Some(module) = world.doc().state.module_map.get(&base_url) {
                inputs.referrer = module.base_url.clone();
                if referrer_policy.is_none() {
                    inputs.referrer_policy = module.referrer_policy;
                }
            }
            inputs
        };
        self.start_module_job(
            realm,
            inputs,
            ModuleContinuation::Import {
                realm,
                token,
                basename,
                specifier,
            },
            None,
            ModuleRoot::External(url),
            false,
        );
    }
}

fn engine_declaration_error() -> crate::js::modules::DynamicImportError {
    DynamicImportError::Parse
}

fn push_module_requests(
    stack: &mut Vec<ModuleRequest>,
    requests: Vec<Url>,
    base_url: &Url,
    referrer_policy: net::ReferrerPolicy,
) {
    for url in requests.into_iter().rev() {
        stack.push(ModuleRequest {
            url,
            referrer: base_url.clone(),
            referrer_policy,
            root: false,
        });
    }
}
