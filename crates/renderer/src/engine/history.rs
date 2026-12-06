// https://html.spec.whatwg.org/multipage/browsing-the-web.html#session-history-entry
// https://html.spec.whatwg.org/multipage/browsing-the-web.html#joint-session-history

use crate::document::LocalDocumentState;
use crate::js::FrameNavigation;

#[derive(Clone, Default)]
pub(super) struct FrameHistoryEntry {
    pub(super) navigation: Option<FrameNavigation>,
    pub(super) state: Option<LocalDocumentState>,
}
