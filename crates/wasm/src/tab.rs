use std::cell::RefCell;
use std::time::Duration;

use browser::{
    AutomationSession, BrowserHandle, ExecuteScriptOptions, FrameInfo, ImportedHistoryEntry,
    TabEvent, TabHandle,
};
use renderer::{FrameId, HistoryHandling, RemoteValue, ScriptSource};

use crate::ax;
use crate::bindings::exports::tinybrowser::browser::engine::{
    AxNode, AxTree, AxTreeOptions, ContentSize, DomError, Event, Exception as WitException,
    Frame as WitFrame, FrameEvent, GotoOutcome as WitGotoOutcome, GuestTab,
    HistoryEntry as WitHistoryEntry, HistoryHandling as WitHistoryHandling, InputEvent,
    NavigationResponse, NavigationStart, NodeHandle, NodeState, OriginStorage, Rect, RenderedFrame,
    ScreenshotFormat, ScreenshotRequest, StorageEntry, TabState as WitTabState, UploadFile,
};
use crate::input;
use crate::runtime;

pub(crate) struct Tab {
    browser: BrowserHandle,
    handle: TabHandle,
    automation: AutomationSession,
    events: RefCell<Option<tokio::sync::mpsc::Receiver<TabEvent>>>,
    pending_events: RefCell<Vec<FrameEvent>>,
    last_response: RefCell<Option<NavigationResponse>>,
}

impl Tab {
    pub(crate) fn new(tab: TabHandle, browser: BrowserHandle) -> Self {
        let automation = browser.open_automation_session();
        let events = tab.subscribe().ok();
        Self {
            browser,
            handle: tab,
            automation,
            events: RefCell::new(events),
            pending_events: RefCell::new(Vec::new()),
            last_response: RefCell::new(None),
        }
    }

    pub(crate) fn mount_initial(&self, url: url::Url, html: String) -> Result<(), String> {
        self.ensure_open()?;
        runtime::drive_sync(self.handle.load_html_at(url, html))?.map_err(|error| error.to_string())
    }

    fn ensure_open(&self) -> Result<(), String> {
        if self.handle.is_closed() {
            Err("tab is closed".to_owned())
        } else {
            Ok(())
        }
    }

    fn drain_events(&self) {
        let mut receiver = self.events.borrow_mut();
        let Some(receiver) = receiver.as_mut() else {
            return;
        };
        while let Ok(event) = receiver.try_recv() {
            if let TabEvent::NavigationResponded {
                status,
                url,
                headers,
                ..
            } = &event
            {
                *self.last_response.borrow_mut() = Some(NavigationResponse {
                    url: url.clone(),
                    status: *status,
                    headers: headers
                        .iter()
                        .map(
                            |(name, value)| crate::bindings::tinybrowser::browser::types::Header {
                                name: name.clone(),
                                value: value.clone(),
                            },
                        )
                        .collect(),
                });
            }
            let url = if matches!(event, TabEvent::Navigated) {
                runtime::drive_sync(self.handle.document_url())
                    .ok()
                    .and_then(Result::ok)
            } else {
                None
            };
            if let Some(entry) = map_event(event, url) {
                self.pending_events.borrow_mut().push(entry);
            }
        }
    }

    fn pump_events(&self) {
        self.drain_events();
    }

    fn history(&self) -> Result<browser::HistorySnapshot, String> {
        runtime::drive_sync(self.handle.history())?.map_err(|error| error.to_string())
    }
}

fn map_event(event: TabEvent, url: Option<String>) -> Option<FrameEvent> {
    let frame = FrameId::MAIN.get();
    let mapped = match event {
        TabEvent::Navigated => Event::Navigated(url.unwrap_or_default()),
        TabEvent::SameDocumentNavigation { .. }
        | TabEvent::NavigationBegan { .. }
        | TabEvent::NavigationRequested { .. }
        | TabEvent::NavigationResponded { .. }
        | TabEvent::FrameNavigated { .. }
        | TabEvent::Crashed => return None,
        TabEvent::NavigationStarted {
            url,
            replace,
            pending,
        } => Event::NavigationStarted(NavigationStart {
            url,
            replace,
            pending,
        }),
        TabEvent::HistoryUpdated {
            url,
            state,
            handling,
        } => Event::HistoryUpdated((
            url,
            state,
            match handling {
                HistoryHandling::Push => WitHistoryHandling::Push,
                HistoryHandling::Replace => WitHistoryHandling::Replace,
            },
        )),
        TabEvent::HistoryTraversal { delta } => Event::HistoryTraversal(delta),
        TabEvent::Load => Event::Load,
        TabEvent::LoadStopped => Event::LoadStopped,
        TabEvent::DomContentLoaded => Event::DomContentLoaded,
        TabEvent::NavigationFailed(failure) => Event::NavigationFailed(format!("{failure:?}")),
        TabEvent::DocumentOpened => Event::DocumentOpened,
        TabEvent::Binding { name, payload } => Event::Binding((name, payload)),
        TabEvent::Console { level, args } => Event::Console((crate::console_level(level), args)),
        TabEvent::FrameAttached { frame, url, .. } => {
            if frame == FrameId::MAIN {
                return None;
            }
            return Some(FrameEvent {
                frame: frame.get(),
                event: Event::FrameAdded(url),
            });
        }
        TabEvent::FrameDetached { frame, .. } => {
            if frame == FrameId::MAIN {
                return None;
            }
            return Some(FrameEvent {
                frame: frame.get(),
                event: Event::FrameRemoved,
            });
        }
        TabEvent::FrameDomContentLoaded { frame, .. } => {
            return Some(FrameEvent {
                frame: frame.get(),
                event: Event::DomContentLoaded,
            });
        }
        TabEvent::FrameLoad { frame, .. } => {
            return Some(FrameEvent {
                frame: frame.get(),
                event: Event::Load,
            });
        }
        TabEvent::ExceptionThrown {
            text,
            filename,
            line,
            column,
            ..
        } => Event::ExceptionThrown(WitException {
            text,
            filename,
            line,
            column,
        }),
        TabEvent::Timer(id) => Event::Timer(id),
        TabEvent::Fetch { status } => Event::Fetch(status),
        TabEvent::FetchFailed => Event::FetchFailed,
        TabEvent::ScriptFailed => Event::ScriptFailed,
        TabEvent::WindowOpened(id) => Event::WindowOpened(id),
    };
    Some(FrameEvent {
        frame,
        event: mapped,
    })
}

impl Drop for Tab {
    fn drop(&mut self) {
        let _ = runtime::drive_sync(self.browser.close_tab(self.handle.id()));
    }
}

impl GuestTab for Tab {
    fn new(url: String, html: String) -> Result<Self, String> {
        let parsed = url::Url::parse(&url).map_err(|_| format!("invalid url: {url}"))?;
        let browser = runtime::handle()?;
        let handle = runtime::drive_sync(browser.create_tab())?;
        let handle = handle.map_err(|error| error.to_string())?;
        let tab = Self::new(handle, browser);
        tab.mount_initial(parsed, html)?;
        Ok(tab)
    }

    fn mount(&self, url: String, html: String) -> Result<(), String> {
        self.ensure_open()?;
        let parsed = url::Url::parse(&url).map_err(|_| format!("invalid url: {url}"))?;
        runtime::drive_sync(self.handle.load_html_at(parsed, html))?
            .map_err(|error| error.to_string())
    }

    fn goto(&self, url: String) -> Result<WitGotoOutcome, String> {
        self.ensure_open()?;
        let outcome =
            runtime::drive_sync(self.handle.goto(&url))?.map_err(|error| error.to_string())?;
        Ok(match outcome {
            browser::GotoOutcome::CrossDocument => WitGotoOutcome::CrossDocument,
            browser::GotoOutcome::Fragment => WitGotoOutcome::Fragment,
        })
    }

    fn back(&self) -> Result<bool, String> {
        self.ensure_open()?;
        let history = self.history()?;
        if history.current_index() == 0 {
            return Ok(false);
        }
        runtime::drive_sync(self.handle.traverse_history(-1))?
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    fn forward(&self) -> Result<bool, String> {
        self.ensure_open()?;
        let history = self.history()?;
        if history.current_index() + 1 >= history.entries().len() {
            return Ok(false);
        }
        runtime::drive_sync(self.handle.traverse_history(1))?.map_err(|error| error.to_string())?;
        Ok(true)
    }

    fn reload(&self) -> Result<(), String> {
        self.ensure_open()?;
        runtime::drive_sync(self.handle.reload())?.map_err(|error| error.to_string())
    }

    fn can_go_back(&self) -> bool {
        self.history()
            .is_ok_and(|history| history.current_index() > 0)
    }

    fn can_go_forward(&self) -> bool {
        self.history()
            .is_ok_and(|history| history.current_index() + 1 < history.entries().len())
    }

    fn owner(&self) -> u64 {
        self.handle.id().get()
    }

    fn url(&self) -> Result<String, String> {
        self.ensure_open()?;
        runtime::drive_sync(self.handle.document_url())?.map_err(|error| error.to_string())
    }

    fn last_response(&self) -> Option<NavigationResponse> {
        self.pump_events();
        self.last_response.borrow().clone()
    }

    fn add_init_script(&self, script: String) -> u64 {
        runtime::drive_sync(self.handle.add_init_script(script, false))
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    fn remove_init_script(&self, id: u64) {
        let _ = runtime::drive_sync(self.handle.remove_init_script(id));
    }

    fn add_binding(&self, name: String) {
        let _ = runtime::drive_sync(self.handle.add_binding(&name, true));
    }

    fn eval(&self, source: String) -> Result<String, String> {
        self.ensure_open()?;
        runtime::drive_sync(self.handle.evaluate(&source))?.map_err(|error| error.to_string())
    }

    fn eval_bounded(&self, source: String, timeout_ms: u64) -> Result<String, String> {
        self.ensure_open()?;
        let value = runtime::drive_sync(self.handle.execute_script(ExecuteScriptOptions {
            frame: FrameId::MAIN,
            source: ScriptSource::Page(&source),
            timeout: Some(Duration::from_millis(timeout_ms.max(1))),
        }))?;
        value
            .map(|value| crate::format_remote_value(&value))
            .map_err(|error| error.to_string())
    }

    fn eval_in(&self, frame: u64, source: String) -> Result<String, String> {
        self.ensure_open()?;
        runtime::drive_sync(self.handle.evaluate_in(FrameId::new(frame), &source))?
            .map_err(|error| error.to_string())
    }

    fn eval_bounded_in(
        &self,
        frame: u64,
        source: String,
        timeout_ms: u64,
    ) -> Result<String, String> {
        self.ensure_open()?;
        let value = runtime::drive_sync(self.handle.execute_script(ExecuteScriptOptions {
            frame: FrameId::new(frame),
            source: ScriptSource::Page(&source),
            timeout: Some(Duration::from_millis(timeout_ms.max(1))),
        }))?;
        value
            .map(|value| crate::format_remote_value(&value))
            .map_err(|error| error.to_string())
    }

    fn frames(&self) -> Result<Vec<WitFrame>, String> {
        self.ensure_open()?;
        let frames =
            runtime::drive_sync(self.handle.frames())?.map_err(|error| error.to_string())?;
        Ok(frames.into_iter().map(frame_info).collect())
    }

    fn content_size(&self, frame: u64) -> Result<ContentSize, String> {
        self.ensure_open()?;
        let (width, height) =
            runtime::drive_sync(self.handle.content_size_in(FrameId::new(frame)))?
                .map_err(|error| error.to_string())?;
        Ok(ContentSize {
            width: f64::from(width),
            height: f64::from(height),
        })
    }

    fn document_generation(&self, frame: u64) -> Result<u64, String> {
        self.ensure_open()?;
        runtime::drive_sync(self.handle.document_generation(FrameId::new(frame)))?
            .map_err(|error| error.to_string())
    }

    fn ax_tree(&self, options: Option<AxTreeOptions>) -> Result<AxTree, String> {
        ax::ax_tree(&self.handle, options)
    }

    fn ax_node(&self, node: NodeHandle) -> Result<AxNode, DomError> {
        ax::ax_node(&self.handle, node)
    }

    fn node_box(&self, node: NodeHandle) -> Result<Option<Rect>, DomError> {
        ax::node_box(&self.handle, node)
    }

    fn node_quads(&self, node: NodeHandle) -> Result<Vec<Rect>, DomError> {
        ax::node_quads(&self.handle, node)
    }

    fn node_state(&self, node: NodeHandle) -> Result<NodeState, DomError> {
        ax::node_state(&self.handle, node)
    }

    fn node_attributes(&self, node: NodeHandle) -> Result<Vec<(String, String)>, DomError> {
        ax::node_attributes(&self.handle, node)
    }

    fn scroll_into_view(&self, node: NodeHandle) -> Result<(), DomError> {
        ax::scroll_into_view(&self.handle, node)
    }

    fn focus_node(&self, node: NodeHandle) -> Result<Option<NodeHandle>, DomError> {
        ax::focus_node(&self.handle, node)
    }

    fn hit_test(&self, x: f64, y: f64) -> Result<Option<NodeHandle>, String> {
        ax::hit_test(&self.handle, x, y)
    }

    fn query_selector(
        &self,
        root: Option<NodeHandle>,
        selector: String,
    ) -> Result<Option<NodeHandle>, DomError> {
        ax::query_selector(&self.handle, root, &selector)
    }

    fn query_selector_all(
        &self,
        root: Option<NodeHandle>,
        selector: String,
    ) -> Result<Vec<NodeHandle>, DomError> {
        ax::query_selector_all(&self.handle, root, &selector)
    }

    fn set_file_input(
        &self,
        selector: String,
        files: Vec<UploadFile>,
        append: bool,
    ) -> Result<(), String> {
        self.ensure_open()?;
        let script = input::upload_script(&selector, &files, append)?;
        let value = runtime::drive_sync(self.handle.execute_browser_script(&script))?
            .map_err(|error| error.to_string())?;
        match value {
            RemoteValue::String(status) if status == "ok" => Ok(()),
            RemoteValue::String(status) => Err(format!("set-file-input: {status}")),
            other => Err(format!("set-file-input: unexpected {other:?}")),
        }
    }

    fn set_extra_headers(
        &self,
        headers: Vec<crate::bindings::tinybrowser::browser::types::Header>,
    ) -> Result<(), String> {
        self.ensure_open()?;
        let pairs: Vec<(String, String)> = headers
            .into_iter()
            .map(|header| (header.name, header.value))
            .collect();
        runtime::drive_sync(self.handle.set_extra_headers(pairs))?
            .map_err(|error| error.to_string())
    }

    fn set_blocked_urls(&self, patterns: Vec<String>) {
        self.automation.set_blocked_urls(self.handle.id(), patterns);
    }

    fn stop_loading(&self) {
        let _ = runtime::drive_sync(self.handle.stop_loading());
    }

    fn screenshot(&self, request: ScreenshotRequest) -> Result<Vec<u8>, String> {
        self.ensure_open()?;
        if request.width == 0 || request.height == 0 {
            return Err("viewport dimensions must be positive".into());
        }
        let format = match request.format {
            ScreenshotFormat::Png => renderer::ScreenshotFormat::Png,
            ScreenshotFormat::Jpeg(quality) => renderer::ScreenshotFormat::Jpeg { quality },
        };
        let clip = request.clip.map(|clip| renderer::ScreenshotClip {
            x: clip.x,
            y: clip.y,
            width: clip.width,
            height: clip.height,
        });
        runtime::drive_sync(self.handle.screenshot_frame(
            FrameId::new(request.frame),
            renderer::ScreenshotRequest {
                viewport_width: request.width,
                viewport_height: request.height,
                clip,
                format,
                omit_background: request.omit_background,
            },
        ))?
        .map_err(|error| error.to_string())
    }

    fn dispatch_input(&self, event: InputEvent) -> Result<(), String> {
        self.ensure_open()?;
        let script = input::action_script(&event)?;
        runtime::drive_sync(self.handle.execute_browser_script(&script))?
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn set_user_agent(&self, value: Option<String>) -> Result<(), String> {
        self.ensure_open()?;
        let identity = match value {
            Some(spec) => {
                Some(net::ValidIdentity::parse_spec(&spec).map_err(|error| error.to_string())?)
            }
            None => None,
        };
        runtime::drive_sync(self.handle.set_identity(identity))?.map_err(|error| error.to_string())
    }

    fn user_agent(&self) -> String {
        runtime::drive_sync(self.handle.identity())
            .ok()
            .and_then(Result::ok)
            .map_or_default(|identity| identity.user_agent.as_str().to_owned())
    }

    fn set_viewport(&self, width: u32, height: u32) -> Result<(), String> {
        self.ensure_open()?;
        if width == 0 || height == 0 {
            return Err("viewport dimensions must be positive".into());
        }
        let viewport = runtime::drive_sync(self.handle.viewport())?
            .map_err(|error| error.to_string())?
            .with_size(width, height);
        runtime::drive_sync(self.handle.set_viewport(viewport))?.map_err(|error| error.to_string())
    }

    fn set_device_scale_factor(&self, value: f64) -> Result<(), String> {
        self.ensure_open()?;
        let scale = renderer::DeviceScaleFactor::new(value)
            .ok_or_else(|| "device scale factor must be a positive finite number".to_owned())?;
        let mut viewport =
            runtime::drive_sync(self.handle.viewport())?.map_err(|error| error.to_string())?;
        viewport.device_scale_factor = scale;
        runtime::drive_sync(self.handle.set_viewport(viewport))?.map_err(|error| error.to_string())
    }

    fn device_scale_factor(&self) -> f64 {
        runtime::drive_sync(self.handle.viewport())
            .ok()
            .and_then(Result::ok)
            .map_or(1.0, |viewport| viewport.device_scale_factor.get())
    }

    fn render(&self, width: u32, height: u32) -> Result<RenderedFrame, String> {
        self.ensure_open()?;
        if width == 0 || height == 0 {
            return Err("viewport dimensions must be positive".into());
        }
        let original =
            runtime::drive_sync(self.handle.viewport())?.map_err(|error| error.to_string())?;
        runtime::drive_sync(self.handle.set_viewport(original.with_size(width, height)))?
            .map_err(|error| error.to_string())?;
        let rendered = runtime::drive_sync(self.handle.render());
        let _ = runtime::drive_sync(self.handle.set_viewport(original));
        let frame = rendered?.map_err(|error| error.to_string())?;
        Ok(RenderedFrame {
            width: frame.width,
            height: frame.height,
            rgba: frame.pixels,
        })
    }

    fn step(&self) -> Option<u64> {
        if self.handle.is_closed() {
            return None;
        }
        runtime::step_all()
    }

    fn events(&self) -> Result<Vec<FrameEvent>, String> {
        if self.handle.is_closed() {
            return Ok(Vec::new());
        }
        self.pump_events();
        Ok(std::mem::take(&mut *self.pending_events.borrow_mut()))
    }

    fn title(&self) -> Result<String, String> {
        self.ensure_open()?;
        runtime::drive_sync(self.handle.document_title())?.map_err(|error| error.to_string())
    }

    fn text(&self) -> Result<String, String> {
        self.ensure_open()?;
        runtime::drive_sync(
            self.handle
                .evaluate("document.body === null ? '' : document.body.innerText"),
        )?
        .map_err(|error| error.to_string())
    }

    fn session_storage(&self, origin: String) -> Vec<StorageEntry> {
        self.browser
            .session_storage(self.handle.id(), &origin)
            .unwrap_or_default()
            .into_iter()
            .map(|(key, value)| StorageEntry { key, value })
            .collect()
    }

    fn clear_session_storage(&self, origin: String) {
        let _ = self
            .browser
            .clear_session_storage(self.handle.id(), &origin);
    }

    fn export_tab_state(&self) -> Result<WitTabState, String> {
        let history = self.history()?;
        let history_index = u32::try_from(history.current_index())
            .map_err(|_| "history index exceeds u32".to_owned())?;
        let entries: Vec<WitHistoryEntry> = history
            .entries()
            .iter()
            .map(|entry| match entry.local_html() {
                Some(html) => WitHistoryEntry::Local((entry.url().to_string(), html.to_owned())),
                None => WitHistoryEntry::Remote(entry.url().to_string()),
            })
            .collect();
        let current = history
            .entries()
            .get(history.current_index())
            .map_or_default(|entry| entry.url().to_string());
        let url = runtime::drive_sync(self.handle.document_url())
            .ok()
            .and_then(Result::ok)
            .filter(|url| !url.is_empty())
            .unwrap_or(current);
        let session_storage = self
            .browser
            .export_session_storage(self.handle.id())
            .unwrap_or_default()
            .into_iter()
            .map(crate::origin_storage_from)
            .collect();
        Ok(WitTabState {
            url,
            history: entries,
            history_index,
            session_storage,
        })
    }

    fn import_tab_state(&self, state: WitTabState) -> Result<(), String> {
        self.ensure_open()?;
        if !state.url.is_empty() {
            url::Url::parse(&state.url).map_err(|_| format!("invalid url: {}", state.url))?;
        }
        let mut entries: Vec<ImportedHistoryEntry> = Vec::with_capacity(state.history.len());
        for entry in state.history {
            let entry = match entry {
                WitHistoryEntry::Remote(url) => ImportedHistoryEntry::Remote {
                    url: url::Url::parse(&url)
                        .map_err(|_| format!("invalid history url: {url}"))?,
                },
                WitHistoryEntry::Local((url, html)) => ImportedHistoryEntry::Local {
                    url: url::Url::parse(&url)
                        .map_err(|_| format!("invalid history url: {url}"))?,
                    html,
                },
            };
            entries.push(entry);
        }
        for group in &state.session_storage {
            self.browser
                .session_storage(self.handle.id(), &group.origin)
                .map_err(|error| error.to_string())?;
        }
        let index = if entries.is_empty() {
            if state.url.is_empty() {
                return Err("tab state has no url and no history".to_owned());
            }
            entries.push(ImportedHistoryEntry::Remote {
                url: url::Url::parse(&state.url)
                    .map_err(|_| format!("invalid url: {}", state.url))?,
            });
            0
        } else {
            let index = usize::try_from(state.history_index)
                .map_err(|_| format!("invalid history index: {}", state.history_index))?;
            if index >= entries.len() {
                return Err(format!(
                    "history index {index} is out of range for {} entries",
                    entries.len()
                ));
            }
            index
        };
        let session_storage: Vec<OriginStorage> = state
            .session_storage
            .into_iter()
            .map(|group| OriginStorage {
                origin: group.origin,
                entries: group.entries,
            })
            .collect();
        runtime::drive_sync(self.handle.import_history(entries, index))?
            .map_err(|error| error.to_string())?;
        self.browser
            .import_session_storage(self.handle.id(), crate::storage_rows_from(session_storage))
            .map_err(|error| error.to_string())
    }

    fn window_id(&self) -> Option<u64> {
        Some(self.handle.id().get())
    }

    fn window_opener(&self) -> Option<u64> {
        runtime::drive_sync(self.handle.opener())
            .ok()
            .and_then(Result::ok)
            .flatten()
            .map(browser::TabId::get)
    }

    fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }
}

fn frame_info(frame: FrameInfo) -> WitFrame {
    WitFrame {
        id: frame.id.get(),
        parent: frame.parent.map(FrameId::get),
        url: frame.url,
    }
}
