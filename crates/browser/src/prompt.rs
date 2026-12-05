// https://html.spec.whatwg.org/multipage/timers-and-user-prompts.html#simple-dialogs
// https://w3c.github.io/webdriver/#user-prompts
// https://w3c.github.io/webdriver-bidi/#module-browsingContext

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use renderer::{FrameId, PromptKind, PromptOutcome};
use tokio::sync::{broadcast, oneshot};

use crate::actor::TabId;
use crate::automation::AutomationSessionId;

const PROMPT_EVENT_CAPACITY: usize = 256;

// https://w3c.github.io/webdriver/#dfn-user-prompt-handler
// https://w3c.github.io/webdriver-bidi/#type-session-UserPromptHandlerType
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptBehavior {
    Accept,
    Dismiss,
    AcceptAndNotify,
    DismissAndNotify,
    Ignore,
}

impl PromptBehavior {
    #[must_use]
    pub const fn notifies(self) -> bool {
        matches!(
            self,
            Self::AcceptAndNotify | Self::DismissAndNotify | Self::Ignore
        )
    }

    #[must_use]
    pub const fn as_bidi_str(self) -> &'static str {
        match self {
            Self::Accept | Self::AcceptAndNotify => "accept",
            Self::Dismiss | Self::DismissAndNotify => "dismiss",
            Self::Ignore => "ignore",
        }
    }
}

// https://w3c.github.io/webdriver-bidi/#type-session-UserPromptHandler
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromptBehaviorMap {
    pub alert: Option<PromptBehavior>,
    pub confirm: Option<PromptBehavior>,
    pub prompt: Option<PromptBehavior>,
    pub default: Option<PromptBehavior>,
}

impl PromptBehaviorMap {
    #[must_use]
    pub const fn uniform(behavior: PromptBehavior) -> Self {
        Self {
            alert: None,
            confirm: None,
            prompt: None,
            default: Some(behavior),
        }
    }

    #[must_use]
    pub fn resolve(self, kind: PromptKind) -> Option<PromptBehavior> {
        let specific = match kind {
            PromptKind::Alert => self.alert,
            PromptKind::Confirm => self.confirm,
            PromptKind::Prompt => self.prompt,
        };
        specific.or(self.default)
    }
}

// https://html.spec.whatwg.org/multipage/timers-and-user-prompts.html#simple-dialogs
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptRequest {
    pub frame: FrameId,
    pub kind: PromptKind,
    pub message: String,
    pub default_value: Option<String>,
}

pub type PromptHandler = dyn Fn(PromptRequest) -> PromptOutcome + Send + Sync;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivePromptInfo {
    pub tab: TabId,
    pub frame: FrameId,
    pub kind: PromptKind,
    pub message: String,
    pub default_value: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptEvent {
    Opened {
        info: ActivePromptInfo,
        handler: PromptBehavior,
    },
    Closed {
        tab: TabId,
        frame: FrameId,
        kind: PromptKind,
        accepted: bool,
        user_text: Option<String>,
    },
}

struct PendingPrompt {
    info: ActivePromptInfo,
    responder: oneshot::Sender<PromptOutcome>,
}

#[derive(Default)]
struct PromptState {
    session_defaults: HashMap<AutomationSessionId, (PromptBehaviorMap, bool)>,
    tab_behaviors: HashMap<(AutomationSessionId, TabId), PromptBehaviorMap>,
    active: HashMap<TabId, PendingPrompt>,
}

impl PromptState {
    fn resolve_for(&self, tab: TabId, kind: PromptKind) -> Option<(PromptBehavior, bool)> {
        let mut best_tab: Option<(AutomationSessionId, PromptBehavior)> = None;
        for ((owner, behavior_tab), map) in &self.tab_behaviors {
            if *behavior_tab == tab
                && let Some(behavior) = map.resolve(kind)
                && best_tab.is_none_or(|(best_owner, _)| *owner > best_owner)
            {
                best_tab = Some((*owner, behavior));
            }
        }
        if let Some((owner, behavior)) = best_tab {
            let hold = self
                .session_defaults
                .get(&owner)
                .is_some_and(|(_, hold)| *hold);
            return Some((behavior, hold));
        }
        let mut best_default: Option<(AutomationSessionId, PromptBehavior, bool)> = None;
        for (owner, (map, hold)) in &self.session_defaults {
            if let Some(behavior) = map.resolve(kind)
                && best_default.is_none_or(|(best_owner, _, _)| *owner > best_owner)
            {
                best_default = Some((*owner, behavior, *hold));
            }
        }
        best_default.map(|(_, behavior, hold)| (behavior, hold))
    }

    fn tab_has_policy(&self, tab: TabId) -> bool {
        !self.session_defaults.is_empty()
            || self
                .tab_behaviors
                .keys()
                .any(|(_, behavior_tab)| *behavior_tab == tab)
    }
}

pub struct PromptBroker {
    state: Mutex<PromptState>,
    events: broadcast::Sender<PromptEvent>,
}

impl Default for PromptBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl PromptBroker {
    #[must_use]
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(PROMPT_EVENT_CAPACITY);
        Self {
            state: Mutex::new(PromptState::default()),
            events,
        }
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<PromptEvent> {
        self.events.subscribe()
    }

    pub fn set_default_behavior(
        &self,
        owner: AutomationSessionId,
        behavior: Option<PromptBehaviorMap>,
        hold_for_classic: bool,
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match behavior {
            Some(map) => {
                state
                    .session_defaults
                    .insert(owner, (map, hold_for_classic));
            }
            None => {
                state.session_defaults.remove(&owner);
            }
        }
    }

    pub fn set_tab_behavior(
        &self,
        owner: AutomationSessionId,
        tab: TabId,
        behavior: Option<PromptBehaviorMap>,
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match behavior {
            Some(map) => {
                state.tab_behaviors.insert((owner, tab), map);
            }
            None => {
                state.tab_behaviors.remove(&(owner, tab));
            }
        }
    }

    pub fn clear_owner_tab(&self, owner: AutomationSessionId, tab: TabId) {
        let pending = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.tab_behaviors.remove(&(owner, tab));
            if state.tab_has_policy(tab) {
                None
            } else {
                state.active.remove(&tab)
            }
        };
        if let Some(pending) = pending {
            self.dismiss_pending(pending);
        }
    }

    pub fn clear_owner(&self, owner: AutomationSessionId) {
        let orphaned: Vec<PendingPrompt> = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.session_defaults.remove(&owner);
            state
                .tab_behaviors
                .retain(|(rule_owner, _), _| *rule_owner != owner);
            let active_tabs: Vec<TabId> = state.active.keys().copied().collect();
            let mut removed = Vec::new();
            for tab in active_tabs {
                if !state.tab_has_policy(tab)
                    && let Some(pending) = state.active.remove(&tab)
                {
                    removed.push(pending);
                }
            }
            removed
        };
        for pending in orphaned {
            self.dismiss_pending(pending);
        }
    }

    #[must_use]
    pub fn active_prompt(&self, tab: TabId) -> Option<ActivePromptInfo> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .get(&tab)
            .map(|pending| pending.info.clone())
    }

    pub fn handle_prompt(&self, tab: TabId, accept: bool, user_text: Option<String>) -> bool {
        let pending = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .remove(&tab);
        let Some(pending) = pending else {
            return false;
        };
        let (outcome, closed_text) = if accept {
            let text = user_text.or_else(|| pending.info.default_value.clone());
            (PromptOutcome::Accepted { text: text.clone() }, text)
        } else {
            (PromptOutcome::Dismissed, None)
        };
        let _ = pending.responder.send(outcome);
        let _ = self.events.send(PromptEvent::Closed {
            tab: pending.info.tab,
            frame: pending.info.frame,
            kind: pending.info.kind,
            accepted: accept,
            user_text: closed_text,
        });
        true
    }

    pub fn dismiss_tab(&self, tab: TabId) {
        let pending = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .tab_behaviors
                .retain(|(_, behavior_tab), _| *behavior_tab != tab);
            state.active.remove(&tab)
        };
        if let Some(pending) = pending {
            self.dismiss_pending(pending);
        }
    }

    fn dismiss_pending(&self, pending: PendingPrompt) {
        let _ = pending.responder.send(PromptOutcome::Dismissed);
        let _ = self.events.send(PromptEvent::Closed {
            tab: pending.info.tab,
            frame: pending.info.frame,
            kind: pending.info.kind,
            accepted: false,
            user_text: None,
        });
    }

    pub async fn open_prompt(
        &self,
        tab: TabId,
        frame: FrameId,
        kind: PromptKind,
        message: String,
        default_value: Option<String>,
    ) -> PromptOutcome {
        let info = ActivePromptInfo {
            tab,
            frame,
            kind,
            message,
            default_value: default_value.clone(),
        };
        let (behavior, hold) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.resolve_for(tab, kind) {
                Some((behavior, hold)) => (behavior, hold),
                None if self.events.receiver_count() > 0 => (PromptBehavior::Ignore, false),
                None => return PromptOutcome::Dismissed,
            }
        };
        if hold || behavior == PromptBehavior::Ignore {
            let (tx, rx) = oneshot::channel();
            {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(previous) = state.active.insert(
                    tab,
                    PendingPrompt {
                        info: info.clone(),
                        responder: tx,
                    },
                ) {
                    let _ = previous.responder.send(PromptOutcome::Dismissed);
                }
            }
            let _ = self.events.send(PromptEvent::Opened {
                info,
                handler: behavior,
            });
            return rx.await.unwrap_or(PromptOutcome::Dismissed);
        }
        if behavior.notifies() {
            let _ = self.events.send(PromptEvent::Opened {
                info,
                handler: behavior,
            });
        }
        let accepted = matches!(
            behavior,
            PromptBehavior::Accept | PromptBehavior::AcceptAndNotify
        );
        let user_text = if accepted { default_value } else { None };
        let _ = self.events.send(PromptEvent::Closed {
            tab,
            frame,
            kind,
            accepted,
            user_text: user_text.clone(),
        });
        if accepted {
            PromptOutcome::Accepted { text: user_text }
        } else {
            PromptOutcome::Dismissed
        }
    }
}
